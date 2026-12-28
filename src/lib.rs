pub mod color;
pub mod confirm;
pub mod edid;
pub mod gamma;
pub mod kanshi;
pub mod known_modes;
pub mod labels;
pub mod modes;
pub mod monitor;
pub mod monitors_xml;
pub mod night_light;
pub mod orientation;
pub mod xwayland;

use core::fmt;
use kanshi::NamedOutput;
use known_modes::ModeHistory;
use lazy_static::lazy_static;
use log::{debug, error, info, warn};
use modes::ModeKey;
use monitor::{LogicalMonitor, Monitor, MonitorApply, MonitorTransform};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::Duration,
};
use swayipc_async::{Connection, Output};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{oneshot, watch, Mutex};
use tokio::time::Instant;
use zbus::{dbus_interface, ConnectionBuilder, SignalContext};
use zvariant::{DeserializeDict, SerializeDict, Type};

lazy_static! {
    static ref ZBUS_CONNECTION: Arc<Mutex<Option<zbus::Connection>>> = Arc::new(Mutex::new(None));
    /// The persistent change awaiting the user's answer, if any.
    static ref PENDING: Mutex<Option<Pending>> = Mutex::new(None);
    /// Held by whatever changes sway's outputs or stores them: an Apply, the
    /// keep or revert of a persistent change, and the watcher. So each of
    /// them reads sway and stores what it read without another one changing
    /// the outputs in between. GetCurrentState never takes it.
    static ref CHANGE_TURN: Mutex<()> = Mutex::new(());
    /// The mode of each monitor seen on, read when first needed.
    static ref MODE_HISTORY: Mutex<ModeHistory> =
        Mutex::new(ModeHistory::load(known_modes::history_path()));
    /// Held while the kanshi profiles are changed and kanshi is reloaded, so
    /// that a reload never stops the kanshi that checks the profiles (see
    /// [`set_aside_invalid_profiles`]), and two changes never interleave.
    /// Taken after the manager, never before.
    static ref KANSHI_PROFILES: Mutex<()> = Mutex::new(());
}

/// How long the user has to keep a persistent change before it is reverted,
/// as in GNOME.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(20);

/// How long `ApplyMonitorsConfig` waits for the prompt to be on screen, with
/// the keyboard, before it replies anyway.
const PROMPT_READY_TIMEOUT: Duration = Duration::from_secs(3);

/// Numbers the persistent changes, so that an answer to one that another
/// change has replaced is ignored.
static CONFIRMATIONS: AtomicU64 = AtomicU64::new(0);

/// Counts the `MonitorsChanged` signals: the monitors, the layout or the
/// primary monitor may have changed since a reader last looked.
static MONITORS_CHANGES: AtomicU64 = AtomicU64::new(0);

/// Counts the changes this daemon answers to: applies, answers to the
/// confirmation prompt, and new outputs from sway. [`xwayland`] sets the X
/// primary again after each of them, even when the primary stays the same.
static DISPLAY_EVENTS: AtomicU64 = AtomicU64::new(0);

fn display_event() {
    DISPLAY_EVENTS.fetch_add(1, Ordering::AcqRel);
}

/// A persistent change awaiting the user's answer. Dropping it cancels the
/// confirmation and closes its prompt.
struct Pending {
    id: u64,
    _cancel: oneshot::Sender<()>,
}

/// A persistent change to confirm, and what keeping or reverting it takes.
struct Confirmation {
    id: u64,
    manager: Arc<Mutex<DisplayManager>>,
    sway_connection: Arc<Mutex<Connection>>,
    /// The output to show the prompt on.
    output: String,
    /// When the change is reverted if the user hasn't answered.
    deadline: Instant,
    /// The sway commands that restore the configuration from before the change.
    previous: Vec<String>,
    /// The primary chosen by the last Apply, and the one from before the change.
    primary: Arc<Mutex<Option<PrimaryChoice>>>,
    previous_primary: Option<PrimaryChoice>,
    profile_name: String,
    profile_buf: Vec<u8>,
    /// The accelerometer and the rotation lock: a revert turns the laptop
    /// panel to the sensor's orientation again.
    orientation: watch::Receiver<orientation::State>,
    /// The configuration applied, and the monitors it was applied to, to
    /// record in monitors.xml if it is kept.
    layout: Vec<MonitorApply>,
    monitors: Vec<Monitor>,
}

/// Stores configrations, interacts with sway IPC and monitors hardware changes
#[derive(Debug, Clone, Serialize, Deserialize, Type, PartialEq)]
pub struct DisplayManager {
    serial: u32,
    monitors: Vec<Monitor>,
    logical_monitors: Vec<LogicalMonitor>,
    properties: DisplayManagerProperties,
}

/// DBus Interface for providing bindings
pub struct DisplayServer {
    manager: Arc<Mutex<DisplayManager>>,
    // TODO: Make independent of sway
    sway_connection: Arc<Mutex<Connection>>,
    /// The primary monitor chosen by the last Apply (see [`PrimaryChoice`]).
    /// A persistent change that is reverted brings the previous one back.
    primary: Arc<Mutex<Option<PrimaryChoice>>>,
    /// The state the last `GetCurrentState` reported, which the next one is
    /// compared with to move the serial on (see [`DisplayManager::report`]).
    last_reported: Mutex<Option<DisplayManager>>,
    /// The accelerometer and the rotation lock (see [`orientation`]).
    orientation: watch::Receiver<orientation::State>,
}

/// What decides the primary monitor that `GetCurrentState` reports: the
/// state the watcher keeps, and the primary chosen by the last Apply.
#[derive(Clone)]
pub struct PrimarySource {
    manager: Arc<Mutex<DisplayManager>>,
    primary: Arc<Mutex<Option<PrimaryChoice>>>,
}

impl PrimarySource {
    /// The state as `GetCurrentState` reports it, and the connector of its
    /// primary monitor (None with no monitor on): the choice of the last
    /// Apply if it was made for the monitors connected now, else the primary
    /// saved with their profile, else the fallback of
    /// [`DisplayManager::mark_primary`]. The profiles are looked for in
    /// `paths`, or where [`get_kanshi_paths`] says.
    pub async fn reported(&self, paths: Option<&KanshiPaths>) -> (DisplayManager, Option<String>) {
        let state = self.manager.lock().await.clone();
        reported_with_primary(state, &self.primary, paths).await
    }

    /// How many changes this daemon has answered to so far (see
    /// [`DISPLAY_EVENTS`]). Read it before [`Self::reported`]: a change that
    /// comes after is then seen as a new one.
    pub fn events(&self) -> u64 {
        DISPLAY_EVENTS.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone, SerializeDict, DeserializeDict, Type, PartialEq)]
#[zvariant(signature = "dict")]
pub struct DisplayManagerProperties {
    #[zvariant(rename = "layout-mode")]
    layout: Option<u32>,
    #[zvariant(rename = "supports-changing-layout-mode")]
    support_layout_change: Option<bool>,
    #[zvariant(rename = "global-scale-required")]
    global_scale: Option<bool>,
    #[zvariant(rename = "legacy-ui-scaling-factor")]
    legacy_scale_factor: Option<i32>,
}

#[derive(Debug)]
pub struct ServerError {
    description: String,
}

#[derive(Clone)]
pub struct KanshiPaths {
    profiles: PathBuf,
    config: PathBuf,
}

#[dbus_interface(name = "org.gnome.Mutter.DisplayConfig")]
impl DisplayServer {
    // The methods take `&self`: zbus runs the `&mut self` methods of an
    // interface one at a time, so GetCurrentState would wait for an Apply,
    // and for the confirmation prompt the Apply waits for.
    pub async fn get_current_state(&self) -> DisplayManager {
        info!("Recieved 'GetCurrentState' request from control-center");
        // One report at a time, each compared with the one before it.
        let mut last = self.last_reported.lock().await;
        let state = self.manager.lock().await.clone();
        let state = reported_state(state, &self.primary).await;
        let state = self.manager.lock().await.report(state, last.as_ref());
        *last = Some(state.clone());
        state
    }

    /// Verify (0), or apply at once, temporarily (1) or persistently (2).
    ///
    /// Neither method saves anything when it applies. A persistent change
    /// shows a prompt instead: kept, it is saved as a kanshi profile;
    /// reverted with Escape, or not answered within [`CONFIRM_TIMEOUT`], the
    /// configuration from just before it comes back. Any change replaces a
    /// persistent one still awaiting an answer, which then stays as it is,
    /// unsaved, as in GNOME.
    ///
    /// MonitorsChanged is emitted only if the change shows in
    /// GetCurrentState: applying the configuration already in place changes
    /// nothing.
    pub async fn apply_monitors_config(
        &self,
        serial: u32,
        method: u32,
        mutter_logical_monitors: Vec<MonitorApply>,
        properties: DisplayManagerProperties,
    ) -> zbus::fdo::Result<()> {
        let called = Instant::now();
        debug!("Configuration Method: {method}");
        let turn = CHANGE_TURN.lock().await;
        // sway is read, and told what to do, without holding the state, so
        // that GetCurrentState answers even while sway is slow to.
        let outputs = self.sway_connection.lock().await.get_outputs().await;
        // Taken before the state, as GetCurrentState takes them.
        let last_reported = self
            .last_reported
            .lock()
            .await
            .as_ref()
            .map(|state| state.monitors.clone());
        let manager_obj = self.manager.lock().await;
        // Monitors plugged in or unplugged since the watcher last looked, or
        // since GetCurrentState last reported them: the configuration was
        // made for other monitors, so refuse it rather than save it as their
        // profile. The watcher tells the panel, which reads the new state
        // and, with it, a new serial.
        match &outputs {
            Ok(outputs) => {
                let (monitors, _) = manager_obj.state_of(outputs);
                if !same_monitors(&manager_obj.monitors, &monitors)
                    || last_reported
                        .as_ref()
                        .is_some_and(|reported| !same_monitors(reported, &monitors))
                {
                    error!("Invalid configuration recieved for method apply_monitors_config: the monitors changed");
                    return Err(zbus::fdo::Error::InvalidArgs(String::from(
                        "The monitors changed",
                    )));
                }
            }
            Err(e) => error!("Error getting output information from sway: {e}"),
        }
        debug!("Serial: {} {}", manager_obj.serial, serial);
        if serial != manager_obj.serial {
            error!("Invalid configuration recieved for method apply_monitors_config: Wrong serial");
            return Err(zbus::fdo::Error::InvalidArgs(String::from("Wrong serial")));
        }
        if method > 2 {
            error!("Invalid configuration recieved for method apply_monitors_config: Invalid method {method}");
            return Err(zbus::fdo::Error::InvalidArgs(String::from(
                "Invalid method",
            )));
        }
        // Only the logical layout mode is implemented. The request's
        // properties are options for this request: they never replace the
        // properties GetCurrentState reports.
        if let Some(layout) = properties.layout {
            if layout != 1 {
                return Err(zbus::fdo::Error::InvalidArgs(String::from(
                    "Can't set layout mode",
                )));
            }
        }
        // Verify the whole configuration before changing anything: an Apply
        // that cannot be satisfied is rejected atomically, and a verify call
        // must leave no state behind, nor touch a change awaiting an answer.
        for mutter_logical_mointor in &mutter_logical_monitors {
            mutter_logical_mointor.verify(
                &self.sway_connection,
                &manager_obj.monitors,
                &manager_obj.logical_monitors,
            )?;
        }
        verify_layout(&mutter_logical_monitors, &manager_obj.monitors)?;
        if method == 0 {
            return Ok(());
        }

        // verify_layout made sure there is exactly one primary.
        let primary = mutter_logical_monitors
            .iter()
            .find(|logical| logical.is_primary())
            .map(|logical| logical.connector().to_string())
            .unwrap_or_default();

        let (profile_name, profile_buf) = manager_obj.saved_profile(&mutter_logical_monitors);
        let commands = manager_obj.sway_commands(&mutter_logical_monitors);
        let before = manager_obj.clone();
        drop(manager_obj);
        let before = reported_state(before, &self.primary).await;
        // What a revert goes back to: the outputs as they are now, which may
        // be a persistent change still awaiting an answer, as in GNOME.
        let previous = match outputs {
            Ok(outputs) => restore_commands(&outputs),
            Err(e) => {
                return Err(zbus::fdo::Error::Failed(format!(
                    "Cannot read the outputs: {e}"
                )))
            }
        };
        if let Err(e) = run_sway(&self.sway_connection, &commands).await {
            error!("Error applying the configuration: {e}");
            if let Err(e) = run_sway(&self.sway_connection, &previous).await {
                error!("Error restoring the configuration: {e}");
            }
            return Err(zbus::fdo::Error::Failed(e));
        }
        info!(
            "Applied configuration (method {method}): {}",
            commands.join("; ")
        );
        // This change replaces the one awaiting an answer, if any.
        if PENDING.lock().await.take().is_some() {
            info!("A newer configuration replaces the one awaiting confirmation");
        }
        let outputs = self.sway_connection.lock().await.get_outputs().await;
        let mut manager_obj = self.manager.lock().await;
        match outputs {
            Ok(outputs) => {
                let (monitors, logical_monitors) = manager_obj.state_with_modes_of(&outputs).await;
                manager_obj.update(monitors, logical_monitors);
            }
            Err(e) => error!("Error getting output information from sway: {e}"),
        }
        // The primary changes at once, like the layout.
        let previous_primary = self
            .primary
            .lock()
            .await
            .replace((monitor_set(&manager_obj.monitors), primary));
        display_event();
        let after = manager_obj.clone();
        drop(manager_obj);
        let mut ready = None;
        if method == 2 {
            let id = CONFIRMATIONS.fetch_add(1, Ordering::Relaxed) + 1;
            let (cancel_tx, cancel_rx) = oneshot::channel();
            let (ready_tx, ready_rx) = oneshot::channel();
            *PENDING.lock().await = Some(Pending {
                id,
                _cancel: cancel_tx,
            });
            let confirmation = Confirmation {
                id,
                manager: Arc::clone(&self.manager),
                sway_connection: Arc::clone(&self.sway_connection),
                output: prompt_output(&self.sway_connection).await,
                deadline: called + CONFIRM_TIMEOUT,
                previous,
                primary: Arc::clone(&self.primary),
                previous_primary,
                profile_name,
                profile_buf,
                orientation: self.orientation.clone(),
                layout: mutter_logical_monitors.clone(),
                monitors: after.monitors.clone(),
            };
            tokio::spawn(confirmation.run(cancel_rx, ready_tx));
            ready = Some(ready_rx);
        }
        let changed = !reports_alike(&reported_state(after, &self.primary).await, &before);
        drop(turn);
        if changed {
            DisplayManager::emit_monitors_changed().await?;
        }
        // Reply once the prompt can take the answer: the caller may press
        // Enter as soon as the call returns.
        if let Some(ready) = ready {
            if tokio::time::timeout(PROMPT_READY_TIMEOUT, ready)
                .await
                .is_err()
            {
                warn!("The confirmation prompt is not on screen yet");
            }
        }
        Ok(())
    }

    #[dbus_interface(property)]
    pub async fn apply_monitors_config_allowed(&self) -> bool {
        info!("Call to apply_monitors_config");
        true
    }

    /// Night Light is applied by this daemon (see `night_light`).
    #[dbus_interface(property)]
    pub async fn night_light_supported(&self) -> bool {
        true
    }

    /// Whether this daemon turns the laptop panel with the device: while the
    /// sensor service has an accelerometer and a laptop panel is connected,
    /// on or off, as in GNOME. Changes are announced by the watcher (see
    /// [`DisplayManager::watch_changes`]).
    #[dbus_interface(property)]
    pub async fn panel_orientation_managed(&self) -> bool {
        let has_accelerometer = self.orientation.borrow().has_accelerometer;
        has_accelerometer && self.manager.lock().await.has_laptop_panel()
    }

    #[dbus_interface(signal)]
    pub async fn monitors_changed(&self, ctxt: &SignalContext<'_>) -> zbus::Result<()>;
}

impl DisplayServer {
    pub async fn new(
        manager: Arc<Mutex<DisplayManager>>,
        sway_connection: Arc<Mutex<Connection>>,
        orientation: watch::Receiver<orientation::State>,
    ) -> DisplayServer {
        DisplayServer {
            manager,
            sway_connection,
            primary: Arc::new(Mutex::new(None)),
            last_reported: Mutex::new(None),
            orientation,
        }
    }

    /// What tells which monitor this server reports as primary, for the
    /// other parts of the daemon (see [`PrimaryMonitor`]).
    pub fn primary_monitor(&self) -> PrimaryMonitor {
        PrimaryMonitor {
            chosen: Arc::clone(&self.primary),
        }
    }

    /// What decides the primary monitor this server reports, for
    /// [`xwayland`] to follow.
    pub fn primary_source(&self) -> PrimarySource {
        PrimarySource {
            manager: Arc::clone(&self.manager),
            primary: Arc::clone(&self.primary),
        }
    }

    /// The primary chosen by the last Apply, shared with
    /// [`DisplayManager::watch_changes_with_primary`], which sets it when it
    /// applies a configuration from monitors.xml.
    pub fn primary_choice(&self) -> Arc<Mutex<Option<PrimaryChoice>>> {
        Arc::clone(&self.primary)
    }

    pub async fn run_server(self) -> Result<(), Box<dyn Error>> {
        info!("Starting display daemon");
        // kanshi starts after this daemon: make sure it can load the profiles,
        // and only those that fit the monitors connected now.
        let kanshi_paths = get_kanshi_paths().await?;
        let outputs = self.sway_connection.lock().await.get_outputs().await?;
        // An output that is already off is offered modes too, so that the
        // Displays panel can switch it on.
        let (monitors, logical_monitors) = self
            .manager
            .lock()
            .await
            .state_with_modes_of(&outputs)
            .await;
        let profiles = KANSHI_PROFILES.lock().await;
        set_aside_invalid_profiles(&kanshi_paths).await;
        hold_profiles_for_other_monitors(&kanshi_paths, &connected_outputs(&monitors));
        drop(profiles);
        // The first GetCurrentState, which may come as soon as the name is
        // taken, reports these outputs, at the first serial.
        self.manager
            .lock()
            .await
            .start_with(monitors, logical_monitors);

        let mut connection = ZBUS_CONNECTION.lock().await;
        *connection = Some(
            ConnectionBuilder::session()?
                .name("org.gnome.Mutter.DisplayConfig")?
                .serve_at("/org/gnome/Mutter/DisplayConfig", self)?
                // The Displays panel's monitor labels, which regolith-powerd
                // passes on from org.gnome.Shell.
                .serve_at(labels::PATH, labels::MonitorLabels::new())?
                .build()
                .await?,
        );
        Ok(())
    }
}
impl DisplayManager {
    pub async fn new() -> DisplayManager {
        DisplayManager {
            serial: 0,
            monitors: Vec::new(),
            logical_monitors: Vec::new(),
            properties: DisplayManagerProperties::new(),
        }
    }

    /// Follow sway's outputs: every 700 ms, remember the mode of each that is
    /// on (see [`ModeHistory`]), store them if they changed (see
    /// [`DisplayManager::update`]), tell the Displays panel, and hold back or
    /// restore the profiles kept to particular monitors.
    ///
    /// sway is read without holding the state, so that GetCurrentState
    /// answers even while sway is slow to.
    ///
    /// Also turn the laptop panel with the device, as GNOME does: whenever
    /// its orientation is managed (see
    /// [`DisplayServer::panel_orientation_managed`]), the rotation lock is
    /// off, the panel is on and the sensor reports a defined orientation
    /// that the panel doesn't show, the panel is turned to it. That happens
    /// at once when the sensor or the lock changes, and otherwise on the
    /// next look at the outputs, so the panel keeps the orientation through
    /// a layout that kanshi applies for new monitors and through a reverted
    /// change. Whether the orientation is managed is announced when it
    /// changes.
    ///
    /// Returns only on an error, such as the sway IPC connection breaking.
    pub async fn watch_changes(
        manager_obj: Arc<Mutex<DisplayManager>>,
        sway_connection: Arc<Mutex<Connection>>,
        orientation: watch::Receiver<orientation::State>,
    ) -> Result<(), Box<dyn Error>> {
        Self::watch_changes_with_primary(manager_obj, sway_connection, orientation, Arc::default())
            .await
    }

    /// [`DisplayManager::watch_changes`], which also applies GNOME's
    /// monitors.xml when the daemon starts and whenever the set of connected
    /// monitors changes (see [`DisplayManager::apply_monitors_xml`]), and
    /// makes its primary the one `primary` remembers.
    pub async fn watch_changes_with_primary(
        manager_obj: Arc<Mutex<DisplayManager>>,
        sway_connection: Arc<Mutex<Connection>>,
        mut orientation: watch::Receiver<orientation::State>,
        primary: Arc<Mutex<Option<PrimaryChoice>>>,
    ) -> Result<(), Box<dyn Error>> {
        let mut managed = false;
        // The monitors (GNOME's identities) monitors.xml was last looked up for.
        let mut looked_up: Option<Vec<monitors_xml::MonitorSpec>> = None;
        loop {
            let turn = CHANGE_TURN.lock().await;
            let outputs = sway_connection.lock().await.get_outputs().await?;
            let mut manager_obj_lock = manager_obj.lock().await;
            let display_info = manager_obj_lock.state_with_modes_of(&outputs).await;
            // A monitor that went away is a change too.
            let changed = manager_obj_lock.update(display_info.0.clone(), display_info.1.clone());
            if changed {
                display_event();
                debug!("monitors info: {:#?}", manager_obj_lock.monitors);
                debug!("logical monitors: {:#?}", manager_obj_lock.logical_monitors);
            }
            let has_laptop_panel = manager_obj_lock.has_laptop_panel();
            drop(manager_obj_lock);
            let state = *orientation.borrow_and_update();
            let now_managed = state.has_accelerometer && has_laptop_panel;
            let rotated =
                now_managed && Self::orient_panel(&manager_obj, &sway_connection, &state).await;
            drop(turn);
            remember_modes(&display_info.0).await;
            if now_managed != managed {
                managed = now_managed;
                info!("The laptop panel's orientation is managed: {managed}");
                Self::emit_panel_orientation_managed_changed(managed).await?;
            }
            if changed || rotated {
                Self::emit_monitors_changed().await?;
            }
            if changed {
                let kanshi_paths = get_kanshi_paths().await?;
                let _profiles = KANSHI_PROFILES.lock().await;
                if hold_profiles_for_other_monitors(
                    &kanshi_paths,
                    &connected_outputs(&display_info.0),
                ) {
                    if let Err(e) = reload_kanshi().await {
                        error!("Error reloading kanshi configuration: {e}");
                    }
                }
            }
            // The outputs sway has at start-up are the first state, not a
            // change, so the first look counts too.
            if changed || looked_up.is_none() {
                let key = monitors_xml::key_of(&monitors_xml::connected(&display_info.0));
                if looked_up.as_ref() != Some(&key) {
                    looked_up = Some(key);
                    let kanshi_paths = get_kanshi_paths().await?;
                    Self::apply_monitors_xml(
                        &manager_obj,
                        &sway_connection,
                        &primary,
                        &kanshi_paths,
                    )
                    .await?;
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(700)) => {}
                followed = orientation.changed() => {
                    // Nobody follows the sensor any more: just poll.
                    if followed.is_err() {
                        tokio::time::sleep(Duration::from_millis(700)).await;
                    }
                }
            }
        }
    }

    /// Whether a laptop panel is connected, on or off.
    pub fn has_laptop_panel(&self) -> bool {
        self.monitors.iter().any(Monitor::is_builtin)
    }

    /// Turn the laptop panel to the transform `state` asks for (see
    /// [`orientation::State::panel_transform`]), if the panel is on and shows
    /// another one, and update the stored state. Only the panel's transform
    /// changes: its mode, scale and position, and every other output, stay
    /// as they are, and nothing is saved. Returns whether the panel turned.
    ///
    /// The new state is stored as the watcher stores it, so a rotation is a
    /// change like any other: the next GetCurrentState reports it with a new
    /// serial (see [`DisplayManager::report`]), and a configuration composed
    /// for the panel's previous orientation is refused once it has.
    ///
    /// The caller holds [`CHANGE_TURN`]. sway is read, and told what to do,
    /// without holding the state, so that GetCurrentState answers even
    /// while sway is slow to.
    pub async fn orient_panel(
        manager: &Mutex<DisplayManager>,
        sway_connection: &Mutex<Connection>,
        state: &orientation::State,
    ) -> bool {
        let Some(transform) = state.panel_transform() else {
            return false;
        };
        let outputs = match sway_connection.lock().await.get_outputs().await {
            Ok(outputs) => outputs,
            Err(e) => {
                error!("Error getting output information from sway: {e}");
                return false;
            }
        };
        let Some(commands) = rotation_commands(&outputs, transform) else {
            return false;
        };
        if orientation::lock_is_on(state.locked).await {
            return false;
        }
        if let Err(e) = run_sway(sway_connection, &commands).await {
            error!("Error turning the laptop panel: {e}");
            return false;
        }
        info!(
            "Turned the laptop panel to the sensor's orientation: {}",
            commands.join("; ")
        );
        let outputs = sway_connection.lock().await.get_outputs().await;
        let mut manager = manager.lock().await;
        match outputs {
            Ok(outputs) => {
                let (monitors, logical_monitors) = manager.state_with_modes_of(&outputs).await;
                manager.update(monitors, logical_monitors);
            }
            Err(e) => error!("Error getting output information from sway: {e}"),
        }
        true
    }

    /// Apply the configuration GNOME's monitors.xml has for the connected
    /// monitors, as the X11 session would, unless a profile saved by a kept
    /// Apply exists for them: kanshi applies that one. Its primary becomes
    /// the one GetCurrentState reports. Nothing is saved.
    ///
    /// Like an Apply, it takes the change turn, and replaces a persistent
    /// change still awaiting an answer. If sway refuses the configuration,
    /// the outputs go back to how they were.
    ///
    /// Returns an error only if sway can't be read, or MonitorsChanged
    /// can't be emitted.
    async fn apply_monitors_xml(
        manager_obj: &Mutex<DisplayManager>,
        sway_connection: &Mutex<Connection>,
        primary: &Mutex<Option<PrimaryChoice>>,
        kanshi_paths: &KanshiPaths,
    ) -> Result<(), Box<dyn Error>> {
        let turn = CHANGE_TURN.lock().await;
        let manager = manager_obj.lock().await;
        let saved = manager.has_saved_profile(kanshi_paths);
        let connected = monitors_xml::connected(&manager.monitors);
        drop(manager);
        if saved {
            info!("A kanshi profile exists for these monitors: monitors.xml is not used");
            return Ok(());
        }
        let Some(plan) = monitors_xml::find_configuration(&connected) else {
            return Ok(());
        };
        let commands = plan.sway_commands();
        let previous = restore_commands(&sway_connection.lock().await.get_outputs().await?);
        if let Err(e) = run_sway(sway_connection, &commands).await {
            error!("Error applying the configuration from monitors.xml: {e}");
            if let Err(e) = run_sway(sway_connection, &previous).await {
                error!("Error restoring the configuration: {e}");
            }
            return Ok(());
        }
        info!(
            "Applied the configuration from monitors.xml: {}",
            commands.join("; ")
        );
        if PENDING.lock().await.take().is_some() {
            info!("The configuration from monitors.xml replaces the one awaiting confirmation");
        }
        let outputs = sway_connection.lock().await.get_outputs().await?;
        let mut manager = manager_obj.lock().await;
        let (monitors, logical_monitors) = manager.state_with_modes_of(&outputs).await;
        manager.update(monitors, logical_monitors);
        if let Some(connector) = plan.primary() {
            *primary.lock().await = Some((monitor_set(&manager.monitors), connector.to_string()));
        }
        display_event();
        drop(manager);
        drop(turn);
        Self::emit_monitors_changed().await?;
        Ok(())
    }

    /// The kanshi profile that applies `config` to the connected monitors:
    /// its file name and its contents.
    ///
    /// Each monitor is named by its description, or by its connector name if
    /// another connected monitor has the same description or kanshi cannot
    /// read the description back as it is (see [`Monitor::named_by_connector`]).
    /// The file name joins those names, sorted, so the same set of monitors
    /// always maps to the same file (see [`kanshi::profile_file_name`]).
    ///
    /// A connector name says nothing about the monitor plugged into it, so a
    /// profile that uses one also records which monitor it was saved for, in
    /// a comment kanshi ignores, and its file name includes that monitor.
    /// [`hold_profiles_for_other_monitors`] keeps such a profile away from
    /// kanshi while other monitors are on those connectors. Its file name
    /// starts with "zz-", so that kanshi, which applies the first profile
    /// that matches in file name order, prefers a profile saved for the
    /// monitors by their descriptions.
    fn kanshi_profile(&self, config: &[MonitorApply]) -> (String, Vec<u8>) {
        let (profile_name, pinned) = self.kanshi_profile_name();

        let mut profile_buf = Vec::new();
        let mut active_physical_monitors = Vec::new();

        for (connector, description) in &pinned {
            writeln!(
                &mut profile_buf,
                "{PINNED_OUTPUT} {} is {}",
                kanshi::quote(connector),
                kanshi::quote(description)
            )
            .unwrap();
        }
        writeln!(&mut profile_buf, "profile {{").unwrap();
        for mutter_logical_mointor in config {
            let Some(sway_physical_monitor) = mutter_logical_mointor.search_monitor(&self.monitors)
            else {
                continue;
            };

            active_physical_monitors.push(sway_physical_monitor.clone());
            mutter_logical_mointor.save_kanshi(
                &mut profile_buf,
                sway_physical_monitor,
                &self.monitors,
            );
        }

        for disabled_mon in self.get_disabled_monitors(&active_physical_monitors) {
            writeln!(
                &mut profile_buf,
                "\toutput \"{}\" disable",
                disabled_mon.kanshi_name(&self.monitors)
            )
            .expect("Failed to write to file");
        }
        writeln!(&mut profile_buf, "}}").unwrap();
        (profile_name, profile_buf)
    }

    /// The kanshi profile saved for `config`, as [`DisplayManager::kanshi_profile`]
    /// writes it, after a comment that records which monitor is primary.
    fn saved_profile(&self, config: &[MonitorApply]) -> (String, Vec<u8>) {
        let (profile_name, mut profile_buf) = self.kanshi_profile(config);
        let primary = config
            .iter()
            .find(|logical| logical.is_primary())
            .and_then(|logical| logical.search_monitor(&self.monitors));
        if let Some(monitor) = primary {
            let line = format!(
                "{PRIMARY_OUTPUT} {}\n",
                kanshi::quote(&monitor.kanshi_name(&self.monitors))
            );
            profile_buf.splice(0..0, line.into_bytes());
        }
        (profile_name, profile_buf)
    }

    /// The file name of the kanshi profile for the connected monitors (see
    /// [`kanshi::profile_file_name`]), and the outputs it names by connector,
    /// with the monitor saved for each.
    fn kanshi_profile_name(&self) -> (String, Vec<(String, String)>) {
        let outputs: Vec<NamedOutput> = self
            .monitors
            .iter()
            .map(|monitor| {
                let connector = monitor
                    .named_by_connector(&self.monitors)
                    .then(|| monitor.connector().to_string());
                (connector, monitor.get_dpy_name())
            })
            .collect();
        let mut pinned: Vec<(String, String)> = outputs
            .iter()
            .filter_map(|(connector, description)| Some((connector.clone()?, description.clone())))
            .collect();
        pinned.sort();
        (kanshi::profile_file_name(&outputs), pinned)
    }

    /// How earlier versions named the connected monitors in a profile: by
    /// connector only if another monitor had the same description, else by
    /// description, written as it is.
    fn earlier_outputs(&self) -> Vec<NamedOutput> {
        self.monitors
            .iter()
            .map(|monitor| {
                let description = monitor.get_dpy_name();
                let same = self
                    .monitors
                    .iter()
                    .filter(|other| other.get_dpy_name() == description)
                    .count();
                let connector = (same > 1).then(|| monitor.connector().to_string());
                (connector, description)
            })
            .collect()
    }

    /// The file name earlier versions gave the profile of the connected
    /// monitors, if it differs from the name it has now and is a file name.
    fn earlier_profile_name(&self) -> Option<String> {
        let name = kanshi::earlier_profile_file_name(&self.earlier_outputs());
        let is_file_name = !name.is_empty()
            && name.len() <= kanshi::NAME_MAX
            && !name.contains(['/', '\0'])
            && name != "."
            && name != "..";
        (is_file_name && name != self.kanshi_profile_name().0).then_some(name)
    }

    /// Whether `profile` is a profile that earlier versions saved for exactly
    /// the connected monitors, in any arrangement: the comment that records
    /// the primary monitor, if any, the comment for each monitor named by its
    /// connector, sorted, then "profile {", a line for each monitor, in any
    /// order, and "}". They wrote each name as it is, a quote or a newline
    /// included, so the lines are told apart by comparing them with the names
    /// of the connected monitors.
    fn is_earlier_profile(&self, profile: &str) -> bool {
        let outputs = self.earlier_outputs();
        let names: Vec<&str> = outputs
            .iter()
            .map(|(connector, description)| connector.as_deref().unwrap_or(description))
            .collect();
        let mut pinned: Vec<(&str, &str)> = outputs
            .iter()
            .filter_map(|(connector, description)| {
                Some((connector.as_deref()?, description.as_str()))
            })
            .collect();
        pinned.sort();
        let notes: String = pinned
            .iter()
            .map(|(connector, description)| {
                format!("{PINNED_OUTPUT} \"{connector}\" is \"{description}\"\n")
            })
            .collect();
        let primaries = names
            .iter()
            .map(|name| format!("{PRIMARY_OUTPUT} \"{name}\"\n"));
        std::iter::once(String::new())
            .chain(primaries)
            .any(|primary| {
                profile
                    .strip_prefix(primary.as_str())
                    .and_then(|rest| rest.strip_prefix(notes.as_str()))
                    .and_then(|rest| rest.strip_prefix("profile {\n"))
                    .is_some_and(|lines| {
                        names_each_once(lines, &names, &mut vec![false; names.len()])
                    })
            })
    }

    /// Whether a profile is saved for the connected monitors: under the name
    /// it has now, or, until it is saved again, the profile that earlier
    /// versions saved for them under another file name, which kanshi still
    /// loads.
    fn has_saved_profile(&self, paths: &KanshiPaths) -> bool {
        let (profile_name, _) = self.kanshi_profile_name();
        paths.profiles.join(profile_name).exists()
            || self.earlier_profile_name().is_some_and(|earlier| {
                fs::read_to_string(paths.profiles.join(earlier))
                    .is_ok_and(|profile| self.is_earlier_profile(&profile))
            })
    }

    /// The primary monitor saved with the profile of the connected monitors,
    /// by connector. Until that profile is saved again, it may be the profile
    /// that earlier versions saved for them under another file name.
    fn saved_primary(&self, paths: &KanshiPaths) -> Option<String> {
        let (profile_name, _) = self.kanshi_profile_name();
        let profile = fs::read_to_string(paths.profiles.join(profile_name))
            .ok()
            .or_else(|| {
                let earlier = paths.profiles.join(self.earlier_profile_name()?);
                fs::read_to_string(earlier)
                    .ok()
                    .filter(|profile| self.is_earlier_profile(profile))
            })?;
        let name = profile.lines().find_map(|line| {
            let rest = line.trim().strip_prefix(PRIMARY_OUTPUT)?.trim();
            match kanshi::unquote(rest) {
                Some((name, "")) => Some(name),
                // As earlier versions wrote it, unescaped.
                _ => rest
                    .strip_prefix('"')?
                    .strip_suffix('"')
                    .map(str::to_string),
            }
        })?;
        // By connector or by description, as this version or an earlier one
        // named it: a description holds spaces, a connector name none.
        self.monitors
            .iter()
            .find(|monitor| monitor.connector() == name || monitor.get_dpy_name() == name)
            .map(|monitor| monitor.connector().to_string())
    }

    /// Mark exactly one logical monitor as primary, as Mutter always does:
    /// the `chosen` monitor if it is on, else the built-in panel, else the
    /// monitor with the largest mode (the first of them on a tie). Returns
    /// its connector, None if no monitor is on.
    fn mark_primary(&mut self, chosen: Option<&str>) -> Option<String> {
        let active: Vec<&Monitor> = self
            .monitors
            .iter()
            .filter(|monitor| {
                self.logical_monitors
                    .iter()
                    .any(|logical| logical.connector() == monitor.connector())
            })
            .collect();
        let primary = chosen
            .and_then(|chosen| active.iter().find(|monitor| monitor.connector() == chosen))
            .or_else(|| active.iter().find(|monitor| monitor.is_builtin()))
            .or_else(|| {
                active
                    .iter()
                    .fold(None, |best: Option<&&Monitor>, monitor| match best {
                        Some(b) if b.current_area() >= monitor.current_area() => Some(b),
                        _ => Some(monitor),
                    })
            })
            .map(|monitor| monitor.connector().to_string());
        for logical in &mut self.logical_monitors {
            let is_primary = Some(logical.connector()) == primary.as_deref();
            logical.set_primary(is_primary);
        }
        primary
    }

    /// The connectors of the monitors that are on, sorted.
    fn active_connectors(&self) -> Vec<String> {
        let mut active: Vec<String> = self
            .logical_monitors
            .iter()
            .map(|logical| logical.connector().to_string())
            .collect();
        active.sort();
        active
    }

    /// The sway commands that apply `config`: the outputs it names are
    /// enabled, and the others disabled after them, so that some output stays
    /// on all along.
    fn sway_commands(&self, config: &[MonitorApply]) -> Vec<String> {
        let mut commands = Vec::new();
        let mut active = Vec::new();
        for mutter_logical_mointor in config {
            let Some(monitor) = mutter_logical_mointor.search_monitor(&self.monitors) else {
                continue;
            };
            if let Some(command) = mutter_logical_mointor.sway_command(monitor) {
                commands.push(command);
                active.push(monitor.clone());
            }
        }
        for disabled in self.get_disabled_monitors(&active) {
            commands.push(format!("output \"{}\" disable", disabled.connector()));
        }
        commands
    }

    /// Get list of all the monitors that are not active
    fn get_disabled_monitors(&self, active_physical_monitors: &[Monitor]) -> Vec<&Monitor> {
        self.monitors
            .iter()
            .filter(|mon| {
                !active_physical_monitors
                    .iter()
                    .any(|active| active.same_monitor(mon))
            })
            .collect()
    }

    pub async fn emit_monitors_changed() -> zbus::Result<()> {
        MONITORS_CHANGES.fetch_add(1, Ordering::Relaxed);
        let connection = ZBUS_CONNECTION.lock().await;
        info!("Emiting monitor changed");
        if let Some(con) = &*connection {
            con.emit_signal(
                Option::<&str>::None,
                "/org/gnome/Mutter/DisplayConfig",
                "org.gnome.Mutter.DisplayConfig",
                "MonitorsChanged",
                &(),
            )
            .await?;
        }
        Ok(())
    }

    /// Announce a new value of `PanelOrientationManaged`.
    pub async fn emit_panel_orientation_managed_changed(managed: bool) -> zbus::Result<()> {
        let connection = ZBUS_CONNECTION.lock().await;
        if let Some(con) = &*connection {
            let changed =
                HashMap::from([("PanelOrientationManaged", zvariant::Value::from(managed))]);
            con.emit_signal(
                Option::<&str>::None,
                "/org/gnome/Mutter/DisplayConfig",
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &(
                    "org.gnome.Mutter.DisplayConfig",
                    changed,
                    Vec::<&str>::new(),
                ),
            )
            .await?;
        }
        Ok(())
    }

    /// The monitors and logical monitors of sway's `outputs`, with the modes
    /// known for the monitors that report none (see
    /// [`Monitor::keep_known_modes`]).
    fn state_of(&self, outputs: &[Output]) -> (Vec<Monitor>, Vec<LogicalMonitor>) {
        let (mut monitors, logical_monitors) = Self::monitors_of(outputs);
        for monitor in &mut monitors {
            monitor.keep_known_modes(&self.monitors);
        }
        (monitors, logical_monitors)
    }

    /// Store the outputs sway has when the daemon starts, before anyone has
    /// been told about any state: they are the first state, not a change,
    /// so the serial stays and nothing is emitted.
    fn start_with(&mut self, monitors: Vec<Monitor>, logical_monitors: Vec<LogicalMonitor>) {
        self.monitors = monitors;
        self.logical_monitors = logical_monitors;
    }

    /// [`DisplayManager::state_of`], and a monitor that is off and has no
    /// modes, reported by sway or known from earlier in this run, is offered
    /// the mode it was last in while on, or else those its saved kanshi
    /// profiles set (see `recover_modes`).
    async fn state_with_modes_of(&self, outputs: &[Output]) -> (Vec<Monitor>, Vec<LogicalMonitor>) {
        let (mut monitors, logical_monitors) = self.state_of(outputs);
        if monitors.iter().any(Monitor::has_no_modes) {
            recover_modes(&mut monitors).await;
        }
        (monitors, logical_monitors)
    }

    /// The monitors of sway's `outputs`, and the logical monitors of the
    /// active ones.
    fn monitors_of(outputs: &[Output]) -> (Vec<Monitor>, Vec<LogicalMonitor>) {
        let monitors = outputs.iter().map(Monitor::new).collect();
        let logical_monitors = outputs
            .iter()
            .filter(|o| o.active)
            .map(LogicalMonitor::new)
            .collect();
        (monitors, logical_monitors)
    }

    /// Store `monitors` and `logical_monitors` if they differ from the current
    /// state, in any order: a monitor that was added or removed, or whose
    /// modes or properties changed, or a logical monitor that was added,
    /// removed, moved, scaled or rotated, or that now shows another monitor.
    /// Sway's primary flag alone is no change (see
    /// [`LogicalMonitor::same_layout`]). Returns whether they did.
    ///
    /// The serial is left alone: it moves on when the change is reported
    /// (see [`DisplayManager::report`]).
    fn update(&mut self, monitors: Vec<Monitor>, logical_monitors: Vec<LogicalMonitor>) -> bool {
        if same_elements(&self.monitors, &monitors, Monitor::reports_same)
            && same_elements(
                &self.logical_monitors,
                &logical_monitors,
                LogicalMonitor::same_layout,
            )
        {
            return false;
        }
        self.monitors = monitors;
        self.logical_monitors = logical_monitors;
        true
    }

    /// `state`, the state `GetCurrentState` reports now (see
    /// [`reported_state`]), with the serial.
    ///
    /// The serial moves on whenever the state differs from `last`, the
    /// state reported before, as in Mutter: after any Apply or outside
    /// change that shows in the report, the primary alone included. So a
    /// configuration composed for an older state is refused. The new serial
    /// comes with the first report of the new state; until then, the serial
    /// last reported stays valid, and only that one. A change nothing
    /// reports, such as sway's own primary flag, keeps the serial.
    fn report(
        &mut self,
        mut state: DisplayManager,
        last: Option<&DisplayManager>,
    ) -> DisplayManager {
        if last.is_some_and(|last| !last.reports_same(&state)) {
            self.serial = self.serial.wrapping_add(1);
        }
        state.serial = self.serial;
        state
    }

    /// Whether `other` reports the same state, the serial aside, in any
    /// order: the same monitors with the same modes and properties, the
    /// same logical monitors with the same primary, and the same
    /// properties.
    fn reports_same(&self, other: &DisplayManager) -> bool {
        same_elements(&self.monitors, &other.monitors, Monitor::reports_same)
            && same_elements(
                &self.logical_monitors,
                &other.logical_monitors,
                LogicalMonitor::reports_same,
            )
            && self.properties == other.properties
    }
}

/// The primary monitor that `GetCurrentState` reports, for the parts of the
/// daemon that follow it, such as the colour devices (see [`color`]).
#[derive(Clone)]
pub struct PrimaryMonitor {
    /// The primary chosen by the last Apply (see [`PrimaryChoice`]).
    chosen: Arc<Mutex<Option<PrimaryChoice>>>,
}

impl PrimaryMonitor {
    /// The connector of the monitor `GetCurrentState` reports as primary
    /// while sway has these `outputs`, if any is on.
    pub async fn connector(&self, outputs: &[Output]) -> Option<String> {
        let (monitors, logical_monitors) = DisplayManager::monitors_of(outputs);
        let mut state = DisplayManager {
            serial: 0,
            monitors,
            logical_monitors,
            properties: DisplayManagerProperties::new(),
        };
        let remembered = self.chosen.lock().await.clone();
        let chosen = chosen_primary(&state, remembered, None).await;
        state.mark_primary(chosen.as_deref());
        state
            .logical_monitors
            .iter()
            .find(|logical| logical.is_primary())
            .map(|logical| logical.connector().to_string())
    }

    /// A number that changes whenever the monitors, the layout or the
    /// primary monitor may have changed: each `MonitorsChanged` signal.
    pub fn changes(&self) -> u64 {
        MONITORS_CHANGES.load(Ordering::Relaxed)
    }
}

/// The primary monitor chosen for the monitors of `state`, by connector: the
/// one the last Apply chose for these monitors, or else the one saved with
/// their kanshi profile. [`DisplayManager::mark_primary`] falls back from it.
/// The profiles are looked for in `paths`, or where [`get_kanshi_paths`]
/// says.
async fn chosen_primary(
    state: &DisplayManager,
    remembered: Option<PrimaryChoice>,
    paths: Option<&KanshiPaths>,
) -> Option<String> {
    match remembered {
        Some((set, connector)) if set == monitor_set(&state.monitors) => Some(connector),
        _ => match paths {
            Some(paths) => state.saved_primary(paths),
            None => match get_kanshi_paths().await {
                Ok(paths) => state.saved_primary(&paths),
                Err(_) => None,
            },
        },
    }
}

/// Whether `a` and `b` hold the same elements by `same`, in any order. Each
/// list names a connector at most once, so equal lengths and a match in `b`
/// for every element of `a` make the same set.
fn same_elements<T>(a: &[T], b: &[T], same: impl Fn(&T, &T) -> bool) -> bool {
    a.len() == b.len() && a.iter().all(|x| b.iter().any(|y| same(x, y)))
}

/// Whether `a` and `b` are the same monitors (connector, vendor, product and
/// serial), whatever their modes.
fn same_monitors(a: &[Monitor], b: &[Monitor]) -> bool {
    a.len() == b.len()
        && a.iter()
            .all(|monitor| b.iter().any(|other| other.same_monitor(monitor)))
}

/// Offer modes for those of `monitors` that are off with no modes, so that
/// the Displays panel can switch them back on: the mode the monitor was last
/// in while it was on, else the modes its saved kanshi profiles set, else
/// [`known_modes::FALLBACK_MODE`].
async fn recover_modes(monitors: &mut [Monitor]) {
    let history = MODE_HISTORY.lock().await;
    for monitor in monitors.iter_mut().filter(|monitor| monitor.has_no_modes()) {
        if let Some(mode) = history.mode(monitor.identity()) {
            offer_recovered_modes(monitor, &[mode]);
        }
    }
    drop(history);
    if !monitors.iter().any(Monitor::has_no_modes) {
        return;
    }
    // Never seen on since the history was started: what the saved profiles
    // set for it.
    let profiles = match get_kanshi_paths().await {
        Ok(paths) => Some(paths.profiles),
        Err(e) => {
            warn!("Cannot read the kanshi profiles for the modes of monitors that are off: {e}");
            None
        }
    };
    for monitor in monitors.iter_mut().filter(|monitor| monitor.has_no_modes()) {
        let mut modes = profiles.as_deref().map_or_else(Vec::new, |profiles| {
            known_modes::profile_modes(profiles, &monitor.get_dpy_name(), monitor.connector())
        });
        if modes.is_empty() {
            modes.push(known_modes::FALLBACK_MODE);
        }
        offer_recovered_modes(monitor, &modes);
    }
}

fn offer_recovered_modes(monitor: &mut Monitor, modes: &[ModeKey]) {
    info!(
        "Output {} is off and sway reports no modes for it: offering {modes:?}",
        monitor.connector()
    );
    monitor.offer_modes(modes);
}

/// Remember the mode of each of `monitors` that is on (see [`ModeHistory`]).
async fn remember_modes(monitors: &[Monitor]) {
    let mut history = MODE_HISTORY.lock().await;
    for monitor in monitors {
        if let Some(mode) = monitor.current_mode_key() {
            history.remember(monitor.identity(), mode);
        }
    }
}

impl Default for DisplayManagerProperties {
    fn default() -> Self {
        Self::new()
    }
}

impl DisplayManagerProperties {
    pub fn new() -> DisplayManagerProperties {
        DisplayManagerProperties {
            layout: Some(1),
            // Only the logical layout mode is implemented.
            support_layout_change: None,
            global_scale: Some(false),
            legacy_scale_factor: Some(1),
        }
    }
}

impl ServerError {
    fn _produce_error(err: &str) -> ServerError {
        ServerError {
            description: err.to_string(),
        }
    }
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.description)
    }
}

impl Error for ServerError {
    fn description(&self) -> &str {
        &self.description
    }
}

/// The user's home directory: `$HOME`, or else the one in the user's passwd
/// entry, for the environments that don't set `$HOME`. That is what std's
/// home_dir does on Unix (getpwuid_r); it is deprecated only because of its
/// Windows behaviour.
pub(crate) fn home_dir() -> Option<PathBuf> {
    #[allow(deprecated)]
    std::env::home_dir().filter(|home| !home.as_os_str().is_empty())
}

pub async fn get_kanshi_paths() -> zbus::Result<KanshiPaths> {
    let home_dir = home_dir().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no home directory: $HOME is not set and the user has no passwd entry",
        )
    })?;
    let default_path = format!("{}/.config/regolith3/kanshi", home_dir.display());
    let base: PathBuf = match trawlcat::rescat("kanshi.path", Some(default_path.clone())).await {
        Ok(path) => path.into(),
        Err(e) => {
            warn!("Error: {e}");
            default_path.into()
        }
    };
    let profiles = base.join("profiles");
    let config = base.join("config");
    Ok(KanshiPaths { profiles, config })
}

/// Move the profiles that kanshi refuses to load out of the profiles
/// directory, which the kanshi configuration includes as a whole, to
/// "invalid-profiles" next to it, with their contents. One such file keeps
/// kanshi from applying any profile. The installed kanshi tells (see
/// [`kanshi::loads`]); it runs on a thread that may block.
async fn set_aside_invalid_profiles(paths: &KanshiPaths) {
    let paths = paths.clone();
    let checked = tokio::task::spawn_blocking(move || {
        set_aside_profiles_kanshi_refuses(&paths, OsStr::new("kanshi"))
    })
    .await;
    if let Err(e) = checked {
        error!("Cannot check the kanshi profiles: {e}");
    }
}

/// [`set_aside_invalid_profiles`], asking the `kanshi` executable.
///
/// Only if kanshi refuses the whole configuration, and can tell (see
/// [`kanshi::can_tell`]): then each entry that kanshi refuses on its own
/// moves, a directory included. A file may still use an output alias that
/// another file or the configuration itself defines, so each one that moved
/// comes back if kanshi loads the configuration with it. If kanshi refuses
/// the configuration for another reason, even without them, they all come
/// back: moving them would not help.
fn set_aside_profiles_kanshi_refuses(paths: &KanshiPaths, kanshi: &OsStr) {
    if kanshi::loads(kanshi, &paths.config) != Some(false) || !kanshi::can_tell(kanshi) {
        return;
    }
    let aside = paths.profiles.with_file_name("invalid-profiles");
    let mut files: Vec<PathBuf> = fs::read_dir(&paths.profiles)
        .into_iter()
        .flatten()
        .flatten()
        // The include glob skips hidden files.
        .filter(|entry| !entry.file_name().as_bytes().starts_with(b"."))
        .map(|entry| entry.path())
        .collect();
    files.sort();
    let mut moved = Vec::new();
    for path in files {
        if kanshi::loads(kanshi, &path) != Some(false) {
            continue;
        }
        let Some(target) = path.file_name().map(|name| free_path(&aside, name)) else {
            continue;
        };
        match fs::create_dir_all(&aside).and_then(|_| fs::rename(&path, &target)) {
            Ok(()) => moved.push((path, target)),
            Err(e) => {
                error!("kanshi refuses to load profile {path:?}, and it could not be moved: {e}")
            }
        }
    }
    if moved.is_empty() {
        return;
    }
    let loads = kanshi::loads(kanshi, &paths.config) == Some(true);
    if !loads {
        error!(
            "kanshi refuses to load {:?} even without the profiles it refuses on their own: left them where they were",
            paths.config
        );
    }
    moved.retain(|(path, target)| {
        if fs::rename(target, path).is_err() {
            return true;
        }
        if !loads {
            return false;
        }
        if kanshi::loads(kanshi, &paths.config) == Some(true) {
            info!("kanshi loads profile {path:?} with the other profiles: kept it");
            return false;
        }
        // Aside again: it keeps kanshi from loading the rest.
        match fs::rename(path, target) {
            Ok(()) => true,
            Err(e) => {
                error!("kanshi refuses to load profile {path:?}, and it could not be moved: {e}");
                false
            }
        }
    });
    for (path, target) in moved {
        warn!("kanshi refuses to load profile {path:?}: moved it to {target:?}");
    }
}

/// `dir`/`name`, or with ".1", ".2"... after the name if that is taken, so
/// that a file set aside earlier stays.
fn free_path(dir: &Path, name: &OsStr) -> PathBuf {
    let mut path = dir.join(name);
    let mut n = 0;
    while path.symlink_metadata().is_ok() {
        n += 1;
        let mut numbered = name.to_os_string();
        numbered.push(format!(".{n}"));
        path = dir.join(numbered);
    }
    path
}

/// The comment that records, in a kanshi profile, which monitor an output
/// named by its connector was saved for.
const PINNED_OUTPUT: &str = "# regolith-displayd: output";

/// A primary monitor chosen by an Apply: the connectors of the monitors it was
/// made for, and the connector of the primary.
pub type PrimaryChoice = (Vec<String>, String);

/// The comment that records, in a kanshi profile, which output is primary.
const PRIMARY_OUTPUT: &str = "# regolith-displayd: primary";

/// The connectors of `monitors`, sorted: which monitors a choice was made for.
fn monitor_set(monitors: &[Monitor]) -> Vec<String> {
    let mut set: Vec<String> = monitors.iter().map(|m| m.connector().to_string()).collect();
    set.sort();
    set
}

/// The state GetCurrentState reports for `state`, with exactly one primary
/// marked: the one chosen by the last Apply (`remembered`) while the same
/// monitors are connected, else the one saved with their profile.
async fn reported_state(
    state: DisplayManager,
    remembered: &Mutex<Option<PrimaryChoice>>,
) -> DisplayManager {
    reported_with_primary(state, remembered, None).await.0
}

/// [`reported_state`], and the connector of its primary monitor (None with
/// no monitor on). The profiles are looked for in `paths`, or where
/// [`get_kanshi_paths`] says.
async fn reported_with_primary(
    mut state: DisplayManager,
    remembered: &Mutex<Option<PrimaryChoice>>,
    paths: Option<&KanshiPaths>,
) -> (DisplayManager, Option<String>) {
    let remembered = remembered.lock().await.clone();
    let chosen = chosen_primary(&state, remembered, paths).await;
    let primary = state.mark_primary(chosen.as_deref());
    (state, primary)
}

/// Whether two states from [`reported_state`] report alike what an Apply or
/// its revert can change: the serial, the mode of each monitor, the place,
/// scale, rotation and monitors of each logical monitor, and which one is
/// primary. (Comparing logical monitors leaves the primary out.)
fn reports_alike(a: &DisplayManager, b: &DisplayManager) -> bool {
    a.serial == b.serial
        && a.monitors == b.monitors
        && a.logical_monitors == b.logical_monitors
        && a.logical_monitors
            .iter()
            .zip(&b.logical_monitors)
            .all(|(x, y)| x.is_primary() == y.is_primary())
}

/// Refuse a configuration Mutter refuses
/// (`meta_verify_logical_monitor_config_list`), or that sway cannot show:
/// no logical monitor, a monitor used twice, a negative position, overlapping
/// logical monitors, logical monitors not all connected by shared edges, a
/// layout that doesn't start at (0, 0), or not exactly one primary.
/// Each logical monitor has already passed [`MonitorApply::verify`].
fn verify_layout(config: &[MonitorApply], monitors: &[Monitor]) -> zbus::fdo::Result<()> {
    let invalid = |message: &str| Err(zbus::fdo::Error::InvalidArgs(message.to_string()));
    if config.is_empty() {
        return invalid("Monitors config incomplete");
    }
    let mut seen = HashSet::new();
    for logical in config {
        if !seen.insert(logical.connector()) {
            return invalid("A monitor is assigned twice");
        }
    }
    let rects: Vec<(i32, i32, i32, i32)> = config
        .iter()
        .map(|logical| {
            let (x, y) = logical.position();
            let (w, h) = logical.logical_size(monitors);
            // Positions come straight from the D-Bus caller: don't overflow.
            (x, y, x.saturating_add(w), y.saturating_add(h))
        })
        .collect();
    let primaries = config.iter().filter(|logical| logical.is_primary()).count();
    check_layout(&rects, primaries).or_else(invalid)
}

/// The layout rules of [`verify_layout`] for logical monitors at `rects`
/// (left, top, right, bottom), `primaries` of which are primary.
pub(crate) fn check_layout(
    rects: &[(i32, i32, i32, i32)],
    primaries: usize,
) -> Result<(), &'static str> {
    check_layout_shape(rects)?;
    match primaries {
        0 => Err("Config is missing primary logical"),
        1 => Ok(()),
        _ => Err("Config contains multiple primary logical monitors"),
    }
}

/// The layout rules of [`verify_layout`] that don't involve the primary: no
/// negative position, no overlap, connected through shared edges, starting
/// at (0, 0).
pub(crate) fn check_layout_shape(rects: &[(i32, i32, i32, i32)]) -> Result<(), &'static str> {
    if rects.is_empty() {
        return Err("Monitors config incomplete");
    }
    if rects.iter().any(|r| r.0 < 0 || r.1 < 0) {
        return Err("Invalid logical monitor position");
    }
    for (i, a) in rects.iter().enumerate() {
        for b in &rects[i + 1..] {
            if a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3 {
                return Err("Logical monitors overlap");
            }
        }
    }
    // Adjacent: sharing a stretch of an edge, not just a corner
    // (mtk_rectangle_is_adjacent_to).
    let adjacent = |a: &(i32, i32, i32, i32), b: &(i32, i32, i32, i32)| {
        ((a.0 == b.2 || a.2 == b.0) && !(a.3 <= b.1 || a.1 >= b.3))
            || ((a.1 == b.3 || a.3 == b.1) && !(a.2 <= b.0 || a.0 >= b.2))
    };
    let mut reached = vec![false; rects.len()];
    let mut todo = vec![0];
    reached[0] = true;
    while let Some(i) = todo.pop() {
        for j in 0..rects.len() {
            if !reached[j] && adjacent(&rects[i], &rects[j]) {
                reached[j] = true;
                todo.push(j);
            }
        }
    }
    if reached.iter().any(|r| !r) {
        return Err("Logical monitors not adjacent");
    }
    if rects.iter().map(|r| r.0).min() != Some(0) || rects.iter().map(|r| r.1).min() != Some(0) {
        return Err("Logical monitors positions are offset");
    }
    Ok(())
}

/// The connectors a profile names, with the description of the monitor it was
/// saved for on each (see [`DisplayManager::kanshi_profile`]).
fn pinned_outputs(profile: &str) -> Vec<(String, String)> {
    profile
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix(PINNED_OUTPUT)?.trim();
            let quoted = kanshi::unquote(rest).and_then(|(connector, rest)| {
                let (description, rest) = kanshi::unquote(rest.strip_prefix(" is ")?)?;
                rest.is_empty().then_some((connector, description))
            });
            if quoted.is_some() {
                return quoted;
            }
            // As earlier versions wrote it, unescaped.
            let (connector, description) = rest.split_once("\" is \"")?;
            let connector = connector.strip_prefix('"')?;
            let description = description.strip_suffix('"')?;
            Some((connector.to_string(), description.to_string()))
        })
        .collect()
}

/// Whether `lines`, the lines of a profile after "profile {" as earlier
/// versions wrote them, name each of `names` once, in any order, and then
/// end with "}". `read` tells which names have been read so far.
fn names_each_once(lines: &str, names: &[&str], read: &mut [bool]) -> bool {
    if read.iter().all(|read| *read) {
        return lines == "}\n";
    }
    (0..names.len()).any(|i| {
        if read[i] {
            return false;
        }
        // The settings after the name hold no newline.
        let Some((_, rest)) = lines
            .strip_prefix("\toutput \"")
            .and_then(|rest| rest.strip_prefix(names[i]))
            .and_then(|rest| rest.strip_prefix("\" "))
            .and_then(|rest| rest.split_once('\n'))
        else {
            return false;
        };
        read[i] = true;
        let named = names_each_once(rest, names, read);
        read[i] = false;
        named
    })
}

/// Remove the profile that earlier versions saved for the connected
/// monitors under another file name than `profile_name`, which now holds
/// their profile: kanshi would go on loading both, and may apply the old one.
/// Only if it is such a profile (see [`DisplayManager::is_earlier_profile`]):
/// a file for other monitors may have the same name, and stays.
fn remove_superseded_profile(paths: &KanshiPaths, manager: &DisplayManager, profile_name: &str) {
    if manager.kanshi_profile_name().0 != profile_name {
        // Saved for monitors that are no longer the connected ones.
        return;
    }
    let Some(earlier) = manager.earlier_profile_name() else {
        return;
    };
    let path = paths.profiles.join(earlier);
    let Ok(profile) = fs::read_to_string(&path) else {
        return;
    };
    if !manager.is_earlier_profile(&profile) {
        return;
    }
    match fs::remove_file(&path) {
        Ok(()) => info!(
            "Removed kanshi profile {path:?}: the profile of these monitors is {profile_name:?} now"
        ),
        Err(e) => error!("Cannot remove kanshi profile {path:?}: {e}"),
    }
}

/// The description of the monitor on each connector.
fn connected_outputs(monitors: &[Monitor]) -> HashMap<String, String> {
    monitors
        .iter()
        .map(|monitor| (monitor.connector().to_string(), monitor.get_dpy_name()))
        .collect()
}

/// Keep the profiles that name outputs by connector where kanshi reads them
/// only while the monitors they were saved for are on those connectors.
///
/// kanshi matches an output by its connector name or by its description,
/// never both, so a profile for identical monitors would also apply to other
/// monitors plugged into the same connectors. Such profiles move to
/// "profiles-on-hold" next to the profiles directory while any of their
/// connectors is empty or has another monitor, and back when the monitors
/// they were saved for are there again. Returns whether a profile moved.
fn hold_profiles_for_other_monitors(
    paths: &KanshiPaths,
    connected: &HashMap<String, String>,
) -> bool {
    let held = paths.profiles.with_file_name("profiles-on-hold");
    let fits = |profile: &str| {
        pinned_outputs(profile)
            .iter()
            .all(|(connector, description)| connected.get(connector) == Some(description))
    };
    let mut moved = false;
    for entry in fs::read_dir(&paths.profiles)
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        let Ok(profile) = fs::read_to_string(&path) else {
            continue;
        };
        if pinned_outputs(&profile).is_empty() || fits(&profile) {
            continue;
        }
        let target = held.join(entry.file_name());
        match fs::create_dir_all(&held).and_then(|_| fs::rename(&path, &target)) {
            Ok(()) => {
                info!(
                    "Other monitors are connected: holding kanshi profile {}",
                    path.display()
                );
                moved = true;
            }
            Err(e) => error!("Cannot hold kanshi profile {}: {e}", path.display()),
        }
    }
    for entry in fs::read_dir(&held).into_iter().flatten().flatten() {
        let path = entry.path();
        let Ok(profile) = fs::read_to_string(&path) else {
            continue;
        };
        if !fits(&profile) {
            continue;
        }
        let target = paths.profiles.join(entry.file_name());
        // A profile saved since for the same monitors replaces the held one.
        let result = if target.exists() {
            fs::remove_file(&path)
        } else {
            fs::rename(&path, &target)
        };
        match result {
            Ok(()) => {
                info!(
                    "The monitors of kanshi profile {} are connected again",
                    target.display()
                );
                moved = true;
            }
            Err(e) => error!("Cannot restore kanshi profile {}: {e}", path.display()),
        }
    }
    moved
}

/// How [`reload_kanshi`] got kanshi to apply the saved profiles.
#[derive(Debug, PartialEq, Eq)]
pub enum KanshiReload {
    /// A running kanshi was told to re-read its configuration (SIGHUP).
    Signalled,
    /// regolith-init-kanshi.service was started: no kanshi was running, or
    /// the running one could not reload and was stopped.
    StartedService,
    /// The service could not be started either, so kanshi was spawned.
    Spawned,
}

const KANSHI_SERVICE: &str = "regolith-init-kanshi.service";

/// Make kanshi re-read its configuration and apply the matching profile.
///
/// kanshi reloads its config and re-applies the matching profile on SIGHUP, so the
/// running instance (normally regolith-init-kanshi.service) is signalled instead of
/// being killed and replaced. Killing it raced with the replacement: `killall` ran
/// asynchronously and could also kill the new kanshi, sometimes before it applied
/// anything, and neither process was reaped. A kanshi too old to reload on SIGHUP
/// is stopped and started again instead.
pub async fn reload_kanshi() -> zbus::Result<()> {
    let KanshiPaths { config, .. } = get_kanshi_paths().await?;
    let how = reload_or_start_kanshi(&config)?;
    info!("kanshi reload: {how:?}");
    Ok(())
}

/// Pids of live (non-zombie) `kanshi` processes owned by `uid`.
///
/// A zombie is a dead process awaiting reaping, not a running kanshi, but
/// `pkill --exact` matches zombies too. Orphaned zombies from an earlier
/// daemon (reparented to a container init that never reaps) would fool
/// every later Apply into "reloading" a dead process, so the
/// reload-or-start decision is based on live processes only.
fn live_kanshi_pids(uid: u32) -> Vec<u32> {
    let mut pids = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return pids;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.parse::<u32>().is_err() {
            continue;
        }
        // The owner of /proc/<pid> is the process's real uid.
        if fs::metadata(entry.path()).map(|m| m.uid()).ok() != Some(uid) {
            continue;
        }
        let Ok(comm) = fs::read_to_string(entry.path().join("comm")) else {
            continue;
        };
        if comm.trim_end() != "kanshi" {
            continue;
        }
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // pid (comm) state ppid ... — comm may itself contain parens or
        // spaces, so split after the LAST ')'.
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        if stat[close + 1..].split_whitespace().next() == Some("Z") {
            continue;
        }
        if let Ok(pid) = name.parse::<u32>() {
            pids.push(pid);
        }
    }
    pids
}

/// SIGHUP in the signal masks of /proc/<pid>/status: signal n is bit n - 1,
/// and SIGHUP is signal 1.
const SIGHUP_MASK: u64 = 1;

/// Whether a process with this /proc/<pid>/status catches SIGHUP.
fn catches_sighup(status: &str) -> bool {
    status
        .lines()
        .find_map(|line| line.strip_prefix("SigCgt:"))
        .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        .is_some_and(|mask| mask & SIGHUP_MASK != 0)
}

/// Whether kanshi `pid` reloads its configuration on SIGHUP.
///
/// kanshi handles SIGHUP since 1.3. Older versions (1.2.0 on Ubuntu jammy)
/// keep the default action and exit, so they must be restarted instead.
fn reloads_on_sighup(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/status")).is_ok_and(|status| catches_sighup(&status))
}

/// Stop the kanshi processes `pids` and wait until none of them is alive.
///
/// Each one is reaped by its parent: the service manager, or the thread
/// that waits for a kanshi spawned by this daemon.
fn stop_kanshi(uid: u32, pids: &[u32]) {
    let alive = || -> Vec<String> {
        live_kanshi_pids(uid)
            .into_iter()
            .filter(|pid| pids.contains(pid))
            .map(|pid| pid.to_string())
            .collect()
    };
    for signal in ["-TERM", "-KILL"] {
        let targets = alive();
        if targets.is_empty() {
            return;
        }
        let _ = Command::new("kill").arg(signal).args(&targets).status();
        for _ in 0..50 {
            if alive().is_empty() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    warn!("kanshi {:?} did not stop", alive());
}

fn reload_or_start_kanshi(config: &Path) -> std::io::Result<KanshiReload> {
    let uid = fs::metadata("/proc/self")?.uid();
    let live = live_kanshi_pids(uid);
    if !live.is_empty() {
        if live.iter().all(|&pid| reloads_on_sighup(pid)) {
            // A kanshi is running: ask it to reload. pkill also signals any
            // zombie matches, but signalling a zombie is a harmless no-op;
            // what matters is that a live instance was told to reload.
            let _ = Command::new("pkill")
                .args([
                    "--signal",
                    "HUP",
                    "--exact",
                    "--uid",
                    &uid.to_string(),
                    "kanshi",
                ])
                .status();
            return Ok(KanshiReload::Signalled);
        }
        // SIGHUP would kill this kanshi without applying anything. Stop it
        // and start it again: a new kanshi applies the profile on startup.
        info!("kanshi {live:?} does not reload on SIGHUP, restarting it");
        stop_kanshi(uid, &live);
    }

    let started = Command::new("systemctl")
        .args(["--user", "start", KANSHI_SERVICE])
        .status()
        .is_ok_and(|status| status.success());
    if started {
        return Ok(KanshiReload::StartedService);
    }

    let mut child = Command::new("kanshi").arg("-c").arg(config).spawn()?;
    // Reap kanshi when it exits so that it does not linger as a zombie.
    thread::spawn(move || child.wait());
    Ok(KanshiReload::Spawned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    /// Children of this process that are zombies named `name`.
    fn zombie_children(name: &str) -> usize {
        let me = std::process::id().to_string();
        fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| fs::read_to_string(entry.ok()?.path().join("stat")).ok())
            .filter(|stat| {
                // pid (comm) state ppid ...
                let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else {
                    return false;
                };
                let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
                &stat[open + 1..close] == name
                    && rest.first() == Some(&"Z")
                    && rest.get(1) == Some(&me.as_str())
            })
            .count()
    }

    /// Wait until `pid` is listed as a live kanshi. spawn() returns once the
    /// child has started exec, but the kernel gives it its new name a moment
    /// later; until then it is not found by name.
    fn wait_until_live(uid: u32, pid: u32) {
        for _ in 0..100 {
            if live_kanshi_pids(uid).contains(&pid) {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("kanshi {pid} was not seen running");
    }

    fn fake_tool(dir: &Path, name: &str, body: &str) {
        write_script(
            &dir.join(name),
            &format!("#!/bin/sh\necho \"{name} $*\" >> \"$FAKE_LOG\"\n{body}\n"),
        );
    }

    /// Create an executable script that the tests then run. Other tests
    /// spawn processes at the same time, and a child forked while this
    /// process has the script open for writing keeps that descriptor until
    /// it execs; running the script in that window fails with "Text file
    /// busy" (ETXTBSY). So this process never opens the script for writing:
    /// the text goes to a side file, and `install`, a separate process,
    /// creates the executable from it.
    fn write_script(path: &Path, contents: &str) {
        let text = path.with_extension("text");
        fs::write(&text, contents).unwrap();
        let status = Command::new("install")
            .arg("-m")
            .arg("755")
            .arg(&text)
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success(), "install {} failed", path.display());
        fs::remove_file(&text).unwrap();
    }

    fn monitor(connector: &str, make: &str, model: &str, serial: &str) -> Monitor {
        let output = serde_json::from_value(serde_json::json!({
            "id": 1, "name": connector, "make": make, "model": model, "serial": serial,
            "active": true, "dpms": true, "primary": false, "scale": 1.0, "transform": "normal",
            "modes": [{"width": 1920, "height": 1080, "refresh": 60000}],
            "current_mode": {"width": 1920, "height": 1080, "refresh": 60000},
            "rect": {"x": 0, "y": 0, "width": 1920, "height": 1080}
        }))
        .unwrap();
        Monitor::new(&output)
    }

    /// `connector` at `x`, the way the Displays panel applies it.
    fn place(connector: &str, x: i32) -> MonitorApply {
        serde_json::from_value(serde_json::json!({
            "x_pos": x, "y_pos": 0, "scale": 1.0, "transform": 0, "primary": false,
            "monitors": [[connector, "1920x1080@60Hz", {}]]
        }))
        .unwrap()
    }

    fn manager_for(monitors: Vec<Monitor>) -> DisplayManager {
        DisplayManager {
            serial: 0,
            monitors,
            logical_monitors: Vec::new(),
            properties: DisplayManagerProperties::new(),
        }
    }

    fn profile(monitors: Vec<Monitor>, config: &[MonitorApply]) -> (String, String) {
        let (name, contents) = manager_for(monitors).kanshi_profile(config);
        (name, String::from_utf8(contents).unwrap())
    }

    fn acme(connector: &str) -> Monitor {
        monitor(connector, "Acme", "View 24", "0")
    }

    fn laptop_panel() -> Monitor {
        monitor("eDP-1", "BOE", "0x0BCA", "Unknown")
    }

    #[test]
    fn identical_monitors_are_named_by_connector() {
        let (name, contents) = profile(
            vec![acme("DP-1"), acme("DP-2")],
            &[place("DP-1", 0), place("DP-2", 1920)],
        );
        assert_eq!(name, "zz-DP-1=Acme_View_24_0__DP-2=Acme_View_24_0");
        assert_eq!(
            contents,
            "# regolith-displayd: output \"DP-1\" is \"Acme View 24 0\"\n\
             # regolith-displayd: output \"DP-2\" is \"Acme View 24 0\"\n\
             profile {\n\
             \toutput \"DP-1\" mode 1920x1080@60Hz position 0,0 transform normal scale 1 enable\n\
             \toutput \"DP-2\" mode 1920x1080@60Hz position 1920,0 transform normal scale 1 enable\n\
             }\n"
        );
    }

    #[test]
    fn only_identical_monitors_are_named_by_connector() {
        let monitors = vec![acme("DP-2"), laptop_panel(), acme("DP-1")];
        let (name, contents) = profile(monitors, &[place("eDP-1", 0), place("DP-1", 1920)]);
        assert_eq!(
            name,
            "zz-BOE_0x0BCA_Unknown__DP-1=Acme_View_24_0__DP-2=Acme_View_24_0"
        );
        assert_eq!(
            contents,
            "# regolith-displayd: output \"DP-1\" is \"Acme View 24 0\"\n\
             # regolith-displayd: output \"DP-2\" is \"Acme View 24 0\"\n\
             profile {\n\
             \toutput \"BOE 0x0BCA Unknown\" mode 1920x1080@60Hz position 0,0 transform normal scale 1 enable\n\
             \toutput \"DP-1\" mode 1920x1080@60Hz position 1920,0 transform normal scale 1 enable\n\
             \toutput \"DP-2\" disable\n\
             }\n"
        );
    }

    #[test]
    fn distinct_monitors_are_named_by_description() {
        // The same file name and contents as before identical monitors were
        // told apart, so existing profiles are overwritten in place.
        let monitors = vec![
            monitor("DP-1", "LG", "27GL850", "007NTAB1C123"),
            monitor("HDMI-A-1", "Dell Inc.", "DELL U2415", "7MT0167G1V0L"),
            laptop_panel(),
        ];
        let (name, contents) = profile(monitors, &[place("HDMI-A-1", 0), place("DP-1", 1920)]);
        assert_eq!(
            name,
            "BOE_0x0BCA_Unknown__Dell_Inc._DELL_U2415_7MT0167G1V0L__LG_27GL850_007NTAB1C123"
        );
        assert_eq!(
            contents,
            "profile {\n\
             \toutput \"Dell Inc. DELL U2415 7MT0167G1V0L\" mode 1920x1080@60Hz position 0,0 transform normal scale 1 enable\n\
             \toutput \"LG 27GL850 007NTAB1C123\" mode 1920x1080@60Hz position 1920,0 transform normal scale 1 enable\n\
             \toutput \"BOE 0x0BCA Unknown\" disable\n\
             }\n"
        );
    }

    /// Monitors whose descriptions kanshi cannot read back as they are: a
    /// newline that would end the profile and start another, double quotes,
    /// a tab, pattern characters, a backslash and a leading "$"; and one with
    /// slashes, which kanshi reads as they are.
    fn unusual_monitors() -> Vec<Monitor> {
        vec![
            monitor(
                "DP-1",
                "Acme\"\n}\nprofile {\n\toutput \"*\" disable",
                "M1",
                "S1",
            ),
            monitor("DP-2", "$work", "View[24]", "S*1 \\"),
            monitor("DP-3", "../Acme", "M/1", "S1"),
            monitor("HDMI-A-1", "Acme \"Pro\"", "M\t1", "S1"),
        ]
    }

    #[test]
    fn unusual_descriptions_cannot_add_to_the_profile() {
        let monitors = unusual_monitors();
        let (_, contents) = profile(
            monitors.clone(),
            &[place("DP-1", 0), place("DP-2", 1920), place("DP-3", 3840)],
        );
        assert_eq!(
            contents,
            "# regolith-displayd: output \"DP-1\" is \"Acme\\\"\\u{a}}\\u{a}profile {\\u{a}\\u{9}output \\\"*\\\" disable M1 S1\"\n\
             # regolith-displayd: output \"DP-2\" is \"$work View[24] S*1 \\\\\"\n\
             # regolith-displayd: output \"HDMI-A-1\" is \"Acme \\\"Pro\\\" M\\u{9}1 S1\"\n\
             profile {\n\
             \toutput \"DP-1\" mode 1920x1080@60Hz position 0,0 transform normal scale 1 enable\n\
             \toutput \"DP-2\" mode 1920x1080@60Hz position 1920,0 transform normal scale 1 enable\n\
             \toutput \"../Acme M/1 S1\" mode 1920x1080@60Hz position 3840,0 transform normal scale 1 enable\n\
             \toutput \"HDMI-A-1\" disable\n\
             }\n"
        );
        assert_eq!(
            pinned_outputs(&contents),
            [
                ("DP-1".to_string(), monitors[0].get_dpy_name()),
                ("DP-2".to_string(), monitors[1].get_dpy_name()),
                ("HDMI-A-1".to_string(), monitors[3].get_dpy_name())
            ]
        );
        // As earlier versions wrote it.
        assert_eq!(
            pinned_outputs("# regolith-displayd: output \"DP-1\" is \"Acme \\ M1 S1\"\n"),
            [("DP-1".to_string(), "Acme \\ M1 S1".to_string())]
        );
    }

    #[test]
    fn the_primary_monitor_is_read_back_whatever_its_description() {
        let dir =
            std::env::temp_dir().join(format!("displayd-primary-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = KanshiPaths {
            profiles: dir.join("profiles"),
            config: dir.join("config"),
        };
        fs::create_dir_all(&paths.profiles).unwrap();
        let manager = manager_for(vec![
            monitor("DP-1", "Acme \"Pro\"", "M\n1", "S1"),
            monitor("DP-2", "Écran", "{1} #2 'x' ]", "S1"),
        ]);
        for primary in ["DP-1", "DP-2"] {
            let config = [
                arrange("DP-1", 0, primary == "DP-1"),
                arrange("DP-2", 1920, primary == "DP-2"),
            ];
            let (name, contents) = manager.saved_profile(&config);
            fs::write(paths.profiles.join(name), contents).unwrap();
            assert_eq!(manager.saved_primary(&paths).as_deref(), Some(primary));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// `connector` at `x`, primary or not, as the Displays panel applies it.
    fn arrange(connector: &str, x: i32, primary: bool) -> MonitorApply {
        serde_json::from_value(serde_json::json!({
            "x_pos": x, "y_pos": 0, "scale": 1.0, "transform": 0, "primary": primary,
            "monitors": [[connector, "1920x1080@60Hz", {}]]
        }))
        .unwrap()
    }

    #[test]
    fn kanshi_reads_profiles_for_unusual_monitors() {
        let kanshi = Path::new("/usr/bin/kanshi");
        if !kanshi.exists() {
            eprintln!("skipping, kanshi is not installed");
            return;
        }
        let dir =
            std::env::temp_dir().join(format!("displayd-kanshi-unusual-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let profiles = dir.join("profiles");
        fs::create_dir_all(&profiles).unwrap();
        let config = dir.join("config");
        fs::write(&config, format!("include {}/*\n", profiles.display())).unwrap();
        let mut long = unusual_monitors();
        long.push(monitor("DP-4", "Acme", &"L".repeat(300), "S1"));
        for monitors in [unusual_monitors(), long] {
            let (name, contents) = profile(
                monitors,
                &[place("DP-1", 0), place("DP-2", 1920), place("DP-3", 3840)],
            );
            let path = profiles.join(&name);
            assert_eq!(path.parent(), Some(profiles.as_path()), "{name}");
            fs::write(path, contents).unwrap();
        }
        assert_eq!(file_names(&profiles).len(), 2);
        let stderr = kanshi_parse(kanshi, &dir, &config);
        assert!(
            stderr.contains("failed to connect to display"),
            "kanshi rejected the profiles: {stderr}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn profiles_saved_under_earlier_names_are_removed() {
        let dir =
            std::env::temp_dir().join(format!("displayd-superseded-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = KanshiPaths {
            profiles: dir.join("profiles"),
            config: dir.join("config"),
        };
        fs::create_dir_all(&paths.profiles).unwrap();
        let manager = manager_for(vec![
            monitor("DP-1", "Acme", "LG_Ultra", "S1"),
            monitor("DP-2", "Plain", "M2", "S2"),
        ]);
        let (name, _) = manager.kanshi_profile_name();
        assert_eq!(name, "Acme_LG%5FUltra_S1__Plain_M2_S2");
        let earlier = manager.earlier_profile_name().unwrap();
        assert_eq!(earlier, "Acme_LG_Ultra_S1__Plain_M2_S2");
        let saved = |file: &str, contents: &str| {
            fs::write(paths.profiles.join(file), contents).unwrap();
        };
        let old = "# regolith-displayd: primary \"Plain M2 S2\"\n\
                   profile {\n\
                   \toutput \"Plain M2 S2\" mode 1920x1080@60Hz position 0,0 transform normal scale 1 enable\n\
                   \toutput \"Acme LG_Ultra S1\" disable\n\
                   }\n";
        let (_, contents) = manager.saved_profile(&[arrange("DP-1", 0, true)]);
        let contents = String::from_utf8(contents).unwrap();

        // Under the earlier name, files for other monitors stay: one of these
        // monitors, one more, another profile too, or a connector comment
        // that these monitors do not need.
        for other in [
            "profile {\n\toutput \"Acme LG Ultra S1\" enable\n\toutput \"Plain M2 S2\" enable\n}\n"
                .to_string(),
            "profile {\n\toutput \"Acme LG_Ultra S1\" enable\n}\n".to_string(),
            old.replace("}\n", "\toutput \"Plain M3 S3\" disable\n}\n"),
            format!("{old}profile {{\n\toutput \"Plain M2 S2\" enable\n}}\n"),
            format!("# regolith-displayd: output \"DP-1\" is \"Acme LG_Ultra S1\"\n{old}"),
        ] {
            saved(&earlier, &other);
            saved(&name, &contents);
            remove_superseded_profile(&paths, &manager, &name);
            assert_eq!(
                fs::read_to_string(paths.profiles.join(&earlier)).unwrap(),
                other
            );
        }
        // Until the monitors are saved again, the earlier profile has their
        // primary monitor; then it goes.
        fs::remove_file(paths.profiles.join(&name)).unwrap();
        saved(&earlier, old);
        assert_eq!(manager.saved_primary(&paths).as_deref(), Some("DP-2"));
        saved(&name, &contents);
        assert_eq!(manager.saved_primary(&paths).as_deref(), Some("DP-1"));
        remove_superseded_profile(&paths, &manager, &name);
        assert_eq!(file_names(&paths.profiles), [name.as_str()]);
        // Not when the profile was saved for other monitors.
        saved(&earlier, old);
        remove_superseded_profile(&paths, &manager, "another-set");
        assert_eq!(file_names(&paths.profiles).len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn earlier_profiles_with_unusual_names_are_recognised() {
        // A newline: kanshi before 1.6 read such a profile, and an earlier
        // name differs from the name now.
        let manager = manager_for(vec![monitor("DP-1", "Acme", "M\n1", "S1")]);
        let earlier = "profile {\n\
                       \toutput \"Acme M\n1 S1\" mode 1920x1080@60Hz position 0,0 transform normal scale 1 enable\n\
                       }\n";
        assert!(manager.is_earlier_profile(earlier));
        assert_eq!(
            manager.earlier_profile_name().as_deref(),
            Some("Acme_M\n1_S1")
        );
        assert_eq!(manager.kanshi_profile_name().0, "zz-DP-1=Acme_M%0A1_S1");

        // Identical monitors: only with the monitor recorded on each connector.
        let identical = manager_for(vec![
            monitor("DP-1", "Same", "M_1", "S1"),
            monitor("DP-2", "Same", "M_1", "S1"),
        ]);
        let profile = "profile {\n\toutput \"DP-2\" disable\n\toutput \"DP-1\" enable\n}\n";
        let one = "# regolith-displayd: output \"DP-1\" is \"Same M_1 S1\"\n";
        let two = "# regolith-displayd: output \"DP-2\" is \"Same M_1 S1\"\n";
        let elsewhere = "# regolith-displayd: output \"DP-2\" is \"Other M_1 S1\"\n";
        assert!(identical.is_earlier_profile(&format!("{one}{two}{profile}")));
        assert!(identical.is_earlier_profile(&format!(
            "# regolith-displayd: primary \"DP-1\"\n{one}{two}{profile}"
        )));
        for other in [
            profile.to_string(),
            format!("{one}{profile}"),
            format!("{two}{one}{profile}"),
            format!("{one}{elsewhere}{profile}"),
            format!("{one}{two}{elsewhere}{profile}"),
            format!("{one}{two}{profile}{profile}"),
        ] {
            assert!(!identical.is_earlier_profile(&other), "{other}");
        }

        // A name that holds the start of another line: the lines can be read
        // in more than one way, and one of them names each monitor once.
        let tricky = manager_for(vec![
            monitor("DP-1", "X", "Y", "Z"),
            monitor("DP-2", "X", "Y", "Z\" disable\n\toutput \"X Y Z"),
        ]);
        let lines = "profile {\n\
                     \toutput \"X Y Z\" disable\n\
                     \toutput \"X Y Z\" disable\n\
                     \toutput \"X Y Z\" disable\n\
                     }\n";
        assert!(tricky.is_earlier_profile(lines));
        assert!(!tricky.is_earlier_profile(&lines.replacen("\toutput \"X Y Z\" disable\n", "", 1)));
    }

    /// A profile for two identical monitors as written before they were told
    /// apart: kanshi 1.7 and later reject it, and with it every profile.
    const OLD_IDENTICAL_PROFILE: &str = "profile {\n\
        \toutput \"Acme View 24 0\" mode 1920x1080@60Hz position 0,0 transform normal scale 1 enable\n\
        \toutput \"Acme View 24 0\" mode 1920x1080@60Hz position 1920,0 transform normal scale 1 enable\n\
        }\n";

    /// A kanshi that only reads its configuration, and the directory that it
    /// includes: it refuses it if it holds "BROKEN", or "uses $alias" without
    /// "defines $alias". It says it is connected to a compositor unless it
    /// is run where it cannot connect.
    const FAKE_KANSHI: &str = r#"#!/bin/sh
[ "$1" = -c ] || exit 2
if [ -n "$WAYLAND_SOCKET" ] || [ "$WAYLAND_DISPLAY" != /dev/null/regolith-displayd-config-check ]; then
    echo "connected" >&2
    exit 1
fi
dir=$(sed -n 's|^include \(.*\)/\*$|\1|p' "$2")
text=$(cat "$2" && if [ -n "$dir" ]; then for f in "$dir"/*; do cat "$f" || exit 1; done; fi) || exit 1
case $text in *BROKEN*) echo "broken" >&2; exit 1 ;; esac
case $text in *'uses $alias'*)
    case $text in *'defines $alias'*) ;; *) echo "undefined alias" >&2; exit 1 ;; esac ;;
esac
echo "failed to connect to display" >&2
exit 1
"#;

    /// Profiles and a configuration that includes them, in a new directory
    /// named after `test`, with [`FAKE_KANSHI`] there; and the directory.
    fn fake_kanshi_profiles(
        test: &str,
        config: &str,
        profiles: &[(&str, &str)],
    ) -> (KanshiPaths, PathBuf) {
        let dir = std::env::temp_dir().join(format!("displayd-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = KanshiPaths {
            profiles: dir.join("profiles"),
            config: dir.join("config"),
        };
        fs::create_dir_all(&paths.profiles).unwrap();
        write_script(&dir.join("fake-kanshi"), FAKE_KANSHI);
        let include = format!("include {}/*\n", paths.profiles.display());
        fs::write(&paths.config, format!("{config}{include}")).unwrap();
        for (name, contents) in profiles {
            fs::write(paths.profiles.join(name), contents).unwrap();
        }
        (paths, dir)
    }

    #[test]
    fn profiles_kanshi_refuses_are_set_aside() {
        let refused = [("a-broken", "BROKEN\n"), ("d-broken", "profile BROKEN\n")];
        let kept = [
            (".hidden", "BROKEN\n"),
            ("b-dummy", "profile {}\n"),
            // Refused on its own, loaded with the configuration.
            ("c-uses-alias", "uses $alias\n"),
        ];
        let all: Vec<(&str, &str)> = refused.iter().chain(&kept).copied().collect();
        let (paths, dir) = fake_kanshi_profiles("set-aside", "defines $alias\n", &all);
        let kanshi = dir.join("fake-kanshi");
        let kept_names: Vec<&str> = kept.iter().map(|(name, _)| *name).collect();
        let aside = dir.join("invalid-profiles");
        // Set aside earlier, under the same name: it stays.
        fs::create_dir_all(&aside).unwrap();
        fs::write(aside.join("a-broken"), "older\n").unwrap();

        // kanshi cannot be run: nothing can be told.
        set_aside_profiles_kanshi_refuses(&paths, dir.join("missing").as_os_str());
        assert_eq!(file_names(&paths.profiles).len(), 5);

        for _ in 0..2 {
            set_aside_profiles_kanshi_refuses(&paths, kanshi.as_os_str());
            assert_eq!(file_names(&paths.profiles), kept_names);
            assert_eq!(file_names(&aside), ["a-broken", "a-broken.1", "d-broken"]);
            assert_eq!(
                fs::read_to_string(aside.join("a-broken")).unwrap(),
                "older\n"
            );
            assert_eq!(
                fs::read_to_string(aside.join("a-broken.1")).unwrap(),
                "BROKEN\n"
            );
            assert_eq!(
                fs::read_to_string(aside.join("d-broken")).unwrap(),
                "profile BROKEN\n"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn profiles_stay_when_moving_them_cannot_help() {
        let profiles = [("a-broken", "BROKEN\n"), ("b-dummy", "profile {}\n")];
        // The configuration itself is refused, with or without the profiles.
        let (paths, dir) = fake_kanshi_profiles("broken-config", "BROKEN\n", &profiles);
        set_aside_profiles_kanshi_refuses(&paths, dir.join("fake-kanshi").as_os_str());
        assert_eq!(file_names(&paths.profiles), ["a-broken", "b-dummy"]);
        assert!(file_names(&dir.join("invalid-profiles")).is_empty());

        // A kanshi that refuses everything, as kanshi 1.1 does when it has no
        // configuration of its own, whatever it is given.
        let refusing = dir.join("refusing-kanshi");
        write_script(
            &refusing,
            "#!/bin/sh\necho \"no configuration\" >&2\nexit 1\n",
        );
        fs::write(
            &paths.config,
            format!("include {}/*\n", paths.profiles.display()),
        )
        .unwrap();
        set_aside_profiles_kanshi_refuses(&paths, refusing.as_os_str());
        assert_eq!(file_names(&paths.profiles), ["a-broken", "b-dummy"]);
        assert!(file_names(&dir.join("invalid-profiles")).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn profiles_the_installed_kanshi_refuses_are_set_aside() {
        let installed = Path::new("/usr/bin/kanshi");
        if !installed.exists() {
            eprintln!("skipping, kanshi is not installed");
            return;
        }
        let dir = std::env::temp_dir().join(format!("displayd-refused-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = KanshiPaths {
            profiles: dir.join("profiles"),
            config: dir.join("config"),
        };
        fs::create_dir_all(&paths.profiles).unwrap();
        // Through a link with another name, so the reload test does not take
        // it for a running kanshi.
        let kanshi = dir.join("kanshi-check");
        std::os::unix::fs::symlink(installed, &kanshi).unwrap();
        let probe = dir.join("probe");
        fs::write(&probe, OLD_IDENTICAL_PROFILE).unwrap();
        if kanshi::loads(kanshi.as_os_str(), &probe) != Some(false) {
            eprintln!("skipping, this kanshi is older than 1.7");
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        fs::write(
            &paths.config,
            format!(
                "output \"Q R S\" alias $configured\ninclude {}/*\n",
                paths.profiles.display()
            ),
        )
        .unwrap();
        let old = |description: &str| {
            format!(
                "profile {{\n\toutput \"{description}\" mode 1920x1080@60Hz position 0,0 transform normal scale 1 enable\n}}\n"
            )
        };
        // As earlier versions wrote them, for monitors with a double quote, a
        // newline or a leading "$" in their descriptions, or two identical ones.
        let refused = [
            (
                "missing-include",
                "include /nonexistent/profile\n".to_string(),
            ),
            ("old-alias", old("$work M1 S1")),
            ("old-identical", OLD_IDENTICAL_PROFILE.to_string()),
            ("old-newline", old("Acme\n M1 S1")),
            ("old-quote", old("Acme \"Pro\" M1 S1")),
        ];
        let (unusual, contents) = profile(
            unusual_monitors(),
            &[place("DP-1", 0), place("DP-2", 1920), place("DP-3", 3840)],
        );
        let kept = [
            ("dummy".to_string(), "profile {}\n".to_string()),
            (
                "uses-configured-alias".to_string(),
                "profile {\n\toutput $configured enable\n}\n".to_string(),
            ),
            (unusual, contents),
        ];
        for (name, contents) in refused
            .iter()
            .map(|(n, c)| (*n, c))
            .chain(kept.iter().map(|(n, c)| (n.as_str(), c)))
        {
            fs::write(paths.profiles.join(name), contents).unwrap();
        }
        assert_eq!(
            kanshi::loads(kanshi.as_os_str(), &paths.config),
            Some(false)
        );

        set_aside_profiles_kanshi_refuses(&paths, kanshi.as_os_str());

        let mut kept_names: Vec<&str> = kept.iter().map(|(name, _)| name.as_str()).collect();
        kept_names.sort();
        assert_eq!(file_names(&paths.profiles), kept_names);
        let aside = dir.join("invalid-profiles");
        let refused_names: Vec<&str> = refused.iter().map(|(name, _)| *name).collect();
        assert_eq!(file_names(&aside), refused_names);
        for (name, contents) in &refused {
            assert_eq!(&fs::read_to_string(aside.join(name)).unwrap(), contents);
        }
        assert_eq!(kanshi::loads(kanshi.as_os_str(), &paths.config), Some(true));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn profiles_are_replaced_whole() {
        let dir = std::env::temp_dir().join(format!("displayd-write-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let profiles = dir.join("profiles");

        // A new profile, in a profiles directory that doesn't exist yet.
        write_profile(&profiles, "Acme_View_24_0", b"profile {}\n").unwrap();
        assert_eq!(
            fs::read_to_string(profiles.join("Acme_View_24_0")).unwrap(),
            "profile {}\n"
        );
        // A profile saved again for the same monitors replaces the old one.
        write_profile(
            &profiles,
            "Acme_View_24_0",
            OLD_IDENTICAL_PROFILE.as_bytes(),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(profiles.join("Acme_View_24_0")).unwrap(),
            OLD_IDENTICAL_PROFILE
        );
        assert_eq!(file_names(&profiles), ["Acme_View_24_0"]);

        // A profile that can't be replaced (here, a directory with that
        // name) stays as it was, and nothing is left behind.
        fs::create_dir_all(profiles.join("blocked")).unwrap();
        fs::write(profiles.join("blocked/kept"), "kept").unwrap();
        assert!(write_profile(&profiles, "blocked", b"profile {}\n").is_err());
        assert_eq!(
            fs::read_to_string(profiles.join("blocked/kept")).unwrap(),
            "kept"
        );
        assert_eq!(file_names(&profiles), ["Acme_View_24_0", "blocked"]);
        let _ = fs::remove_dir_all(&dir);
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn profiles_for_other_monitors_are_held() {
        let dir = std::env::temp_dir().join(format!("displayd-hold-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let paths = KanshiPaths {
            profiles: dir.join("profiles"),
            config: dir.join("config"),
        };
        let held = dir.join("profiles-on-hold");
        fs::create_dir_all(&paths.profiles).unwrap();
        let pair = vec![laptop_panel(), acme("DP-1"), acme("DP-2")];
        let (identical, contents) = profile(
            pair.clone(),
            &[place("eDP-1", 0), place("DP-1", 1920), place("DP-2", 3840)],
        );
        assert_eq!(
            pinned_outputs(&contents),
            [
                ("DP-1".to_string(), "Acme View 24 0".to_string()),
                ("DP-2".to_string(), "Acme View 24 0".to_string())
            ]
        );
        fs::write(paths.profiles.join(&identical), &contents).unwrap();
        let other = vec![
            laptop_panel(),
            acme("DP-1"),
            monitor("DP-2", "Dell Inc.", "DELL U2415", "7MT0167G1V0L"),
        ];
        let (distinct, distinct_contents) = profile(other.clone(), &[place("eDP-1", 0)]);
        assert!(pinned_outputs(&distinct_contents).is_empty());
        fs::write(paths.profiles.join(&distinct), &distinct_contents).unwrap();
        fs::write(paths.profiles.join("dummy"), "profile {}\n").unwrap();

        // The monitors the profile was saved for: nothing moves.
        assert!(!hold_profiles_for_other_monitors(
            &paths,
            &connected_outputs(&pair)
        ));
        assert_eq!(file_names(&held), Vec::<String>::new());

        // One of the identical monitors is unplugged: the profile is held,
        // so it cannot apply to whatever is plugged into DP-2 next.
        let unplugged = vec![laptop_panel(), acme("DP-1")];
        assert!(hold_profiles_for_other_monitors(
            &paths,
            &connected_outputs(&unplugged)
        ));
        assert_eq!(file_names(&paths.profiles), [distinct.as_str(), "dummy"]);
        assert_eq!(file_names(&held), [identical.as_str()]);

        // Another monitor on DP-2: still held; the other profiles stay.
        assert!(!hold_profiles_for_other_monitors(
            &paths,
            &connected_outputs(&other)
        ));
        assert_eq!(file_names(&paths.profiles), [distinct.as_str(), "dummy"]);

        // The identical monitors are back: so is their profile.
        assert!(hold_profiles_for_other_monitors(
            &paths,
            &connected_outputs(&pair)
        ));
        assert_eq!(
            file_names(&paths.profiles),
            [distinct.as_str(), "dummy", identical.as_str()]
        );
        assert_eq!(file_names(&held), Vec::<String>::new());
        assert_eq!(
            fs::read_to_string(paths.profiles.join(&identical)).unwrap(),
            contents
        );

        // A profile saved since for the same monitors wins over a held copy.
        assert!(hold_profiles_for_other_monitors(
            &paths,
            &connected_outputs(&other)
        ));
        fs::write(paths.profiles.join(&identical), "# newer\n").unwrap();
        assert!(hold_profiles_for_other_monitors(
            &paths,
            &connected_outputs(&pair)
        ));
        assert_eq!(file_names(&held), Vec::<String>::new());
        assert_eq!(
            fs::read_to_string(paths.profiles.join(&identical)).unwrap(),
            "# newer\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Run kanshi on `config` without a compositor. kanshi parses its
    /// configuration first, so it only gets to "failed to connect to display"
    /// when the configuration is valid.
    fn kanshi_parse(kanshi: &Path, dir: &Path, config: &Path) -> String {
        // Through a link with another name, so the reload test does not take
        // it for a running kanshi.
        let link = dir.join("kanshi-parse");
        if !link.exists() {
            std::os::unix::fs::symlink(kanshi, &link).unwrap();
        }
        let output = Command::new(&link)
            .arg("-c")
            .arg(config)
            .env("XDG_RUNTIME_DIR", dir)
            .env("WAYLAND_DISPLAY", "no-compositor")
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    #[test]
    fn kanshi_accepts_profiles_for_identical_monitors() {
        let kanshi = Path::new("/usr/bin/kanshi");
        if !kanshi.exists() {
            eprintln!("skipping, kanshi is not installed");
            return;
        }
        let dir =
            std::env::temp_dir().join(format!("displayd-kanshi-parse-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let profiles = dir.join("profiles");
        fs::create_dir_all(&profiles).unwrap();
        let config = dir.join("config");
        fs::write(&config, format!("include {}/*\n", profiles.display())).unwrap();
        let configs = [
            (
                vec![acme("DP-1"), acme("DP-2")],
                vec![place("DP-1", 0), place("DP-2", 1920)],
            ),
            (
                vec![laptop_panel(), acme("DP-1"), acme("DP-2")],
                vec![place("eDP-1", 0), place("DP-2", 1920)],
            ),
            (
                vec![
                    laptop_panel(),
                    monitor("DP-1", "LG", "27GL850", "007NTAB1C123"),
                ],
                vec![place("DP-1", 0)],
            ),
        ];
        for (monitors, config) in configs {
            let (name, contents) = profile(monitors, &config);
            fs::write(profiles.join(name), contents).unwrap();
        }
        let stderr = kanshi_parse(kanshi, &dir, &config);
        assert!(
            stderr.contains("failed to connect to display"),
            "kanshi rejected the profiles: {stderr}"
        );

        // The old profile, for comparison: kanshi 1.7 and later reject it.
        fs::write(
            profiles.join("Acme_View_24_0__Acme_View_24_0"),
            OLD_IDENTICAL_PROFILE,
        )
        .unwrap();
        let stderr = kanshi_parse(kanshi, &dir, &config);
        eprintln!("kanshi on the old profile: {}", stderr.trim());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sighup_is_caught_only_when_set_in_sigcgt() {
        // kanshi 1.5.1 / 1.9: catches SIGHUP, SIGINT, SIGQUIT and SIGTERM.
        let reloads = "Name:\tkanshi\nSigBlk:\t0000000000000000\nSigIgn:\t0000000080000000\nSigCgt:\t0000000000004007\n";
        // kanshi 1.2.0: default action for SIGHUP; ignored SIGHUP does not reload either.
        let exits = "Name:\tkanshi\nSigBlk:\t0000000000000000\nSigIgn:\t0000000080000007\nSigCgt:\t0000000000000000\n";
        assert!(catches_sighup(reloads));
        assert!(!catches_sighup(exits));
        assert!(!catches_sighup("Name:\tkanshi\n"));
    }

    // One test, because it changes PATH for the whole test process.
    #[test]
    fn reload_signals_running_kanshi_and_falls_back_to_starting_it() {
        let dir = std::env::temp_dir().join(format!("displayd-kanshi-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("log");
        fake_tool(&dir, "pkill", "exit 0");
        fake_tool(&dir, "systemctl", "exit ${FAKE_SYSTEMCTL_RC:-0}");
        fake_tool(&dir, "kanshi", "touch \"$FAKE_LOG.kanshi-ran\"");
        fake_tool(&dir, "killall", "exit 0");
        std::env::set_var("FAKE_LOG", &log);
        std::env::set_var("PATH", format!("{}:/usr/bin:/bin", dir.display()));
        let config = dir.join("config");
        let uid = fs::metadata("/proc/self").unwrap().uid();
        let calls = || fs::read_to_string(&log).unwrap_or_default();

        // Live kanshis: executables whose comm is exactly "kanshi". They
        // live outside PATH so the spawn fallback below still resolves the
        // fake script. One catches SIGHUP like kanshi 1.3 and later; the
        // other keeps the default action like kanshi 1.2. Both are shell
        // scripts, since the kernel takes comm from the executed file name.
        // A copy of a system binary is not usable: a multicall binary such
        // as uutils coreutils dispatches on its name and exits at once.
        // Both wait in the shell's built-in read on a pipe from the test
        // and never fork: a child is also named "kanshi" until it execs,
        // and it would neither catch SIGHUP nor be stopped with its parent.
        let reloading_bin = dir.join("reloading").join("kanshi");
        let exiting_bin = dir.join("exiting").join("kanshi");
        fs::create_dir_all(reloading_bin.parent().unwrap()).unwrap();
        fs::create_dir_all(exiting_bin.parent().unwrap()).unwrap();
        write_script(
            &reloading_bin,
            "#!/bin/sh\ntrap : HUP\nwhile :; do read -r _; done\n",
        );
        write_script(&exiting_bin, "#!/bin/sh\nread -r _\n");
        // Foreign live kanshis (e.g. a developer session running the real
        // thing) make the other scenarios untestable, and must never be
        // stopped by this test.
        let foreign = live_kanshi_pids(uid);
        if !foreign.iter().all(|&pid| reloads_on_sighup(pid)) {
            eprintln!("skipping, foreign kanshi that does not reload on SIGHUP: {foreign:?}");
            let _ = fs::remove_dir_all(&dir);
            return;
        }

        // A kanshi that reloads is running: it is asked to reload, nothing
        // is killed or started.
        let mut reloading = Command::new(&reloading_bin)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        for _ in 0..100 {
            if reloads_on_sighup(reloading.id()) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(live_kanshi_pids(uid).contains(&reloading.id()));
        assert!(reloads_on_sighup(reloading.id()));
        assert_eq!(
            reload_or_start_kanshi(&config).unwrap(),
            KanshiReload::Signalled
        );
        assert_eq!(
            calls(),
            format!("pkill --signal HUP --exact --uid {uid} kanshi\n")
        );
        assert!(
            reloading.try_wait().unwrap().is_none(),
            "the reloading kanshi was stopped"
        );
        reloading.kill().unwrap();
        reloading.wait().unwrap();
        assert!(!live_kanshi_pids(uid).contains(&reloading.id()));

        if !foreign.is_empty() {
            eprintln!("skipping the other scenarios, foreign kanshi running: {foreign:?}");
            let _ = fs::remove_dir_all(&dir);
            return;
        }

        // A kanshi that would die on SIGHUP is running: it is stopped, not
        // signalled, and started again through the systemd unit.
        fs::remove_file(&log).unwrap();
        std::env::set_var("FAKE_SYSTEMCTL_RC", "0");
        let mut exiting = Command::new(&exiting_bin)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        wait_until_live(uid, exiting.id());
        assert!(!reloads_on_sighup(exiting.id()));
        assert_eq!(
            reload_or_start_kanshi(&config).unwrap(),
            KanshiReload::StartedService
        );
        assert_eq!(
            calls(),
            "systemctl --user start regolith-init-kanshi.service\n"
        );
        assert_eq!(
            exiting.wait().unwrap().signal(),
            Some(15),
            "the old kanshi was not stopped with SIGTERM"
        );

        // The same without a systemd user session: stopped, then spawned.
        fs::remove_file(&log).unwrap();
        std::env::set_var("FAKE_SYSTEMCTL_RC", "1");
        let mut exiting = Command::new(&exiting_bin)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        wait_until_live(uid, exiting.id());
        assert_eq!(
            reload_or_start_kanshi(&config).unwrap(),
            KanshiReload::Spawned
        );
        assert_eq!(
            exiting.wait().unwrap().signal(),
            Some(15),
            "the old kanshi was not stopped with SIGTERM"
        );
        assert!(calls().starts_with("systemctl --user start regolith-init-kanshi.service\n"));
        assert!(!calls().contains("pkill"));
        let ran = dir.join("log.kanshi-ran");
        for _ in 0..100 {
            if ran.exists() && zombie_children("kanshi") == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(ran.exists(), "kanshi was not spawned again");
        assert_eq!(
            zombie_children("kanshi"),
            0,
            "the spawned kanshi was not reaped"
        );
        let _ = fs::remove_file(&ran);

        // No kanshi is running: the systemd unit is started. pkill is not
        // even attempted: there is nobody to signal.
        fs::remove_file(&log).unwrap();
        std::env::set_var("FAKE_SYSTEMCTL_RC", "0");
        assert_eq!(
            reload_or_start_kanshi(&config).unwrap(),
            KanshiReload::StartedService
        );
        assert_eq!(
            calls(),
            "systemctl --user start regolith-init-kanshi.service\n"
        );

        // No kanshi and no systemd user session: kanshi is spawned and reaped.
        fs::remove_file(&log).unwrap();
        std::env::set_var("FAKE_SYSTEMCTL_RC", "1");
        assert_eq!(
            reload_or_start_kanshi(&config).unwrap(),
            KanshiReload::Spawned
        );
        for _ in 0..100 {
            if ran.exists() && zombie_children("kanshi") == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(ran.exists(), "kanshi was not spawned");
        assert!(calls().ends_with(&format!("kanshi -c {}\n", config.display())));
        assert_eq!(
            zombie_children("kanshi"),
            0,
            "the spawned kanshi was not reaped"
        );
        assert!(!calls().contains("killall"));

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hotplug_tests {
    use super::*;

    impl DisplayManager {
        /// [`DisplayManager::report`] of the state with `chosen` marked
        /// primary, as [`reported_state`] marks it.
        fn report_choosing(
            &mut self,
            chosen: Option<&str>,
            last: Option<&DisplayManager>,
        ) -> DisplayManager {
            let mut state = self.clone();
            state.mark_primary(chosen);
            self.report(state, last)
        }
    }

    /// A sway output named `connector`, active at `x` with `scale`, in mode
    /// `width`x1080.
    fn sway_output(connector: &str, x: i32, scale: f64, width: i32) -> Output {
        sway_output_with_modes(connector, x, scale, width, &[1920, 1280])
    }

    /// [`sway_output`], with modes of these widths (x1080), in this order.
    fn sway_output_with_modes(
        connector: &str,
        x: i32,
        scale: f64,
        width: i32,
        widths: &[i32],
    ) -> Output {
        let modes: Vec<_> = widths
            .iter()
            .map(|w| serde_json::json!({"width": w, "height": 1080, "refresh": 60000}))
            .collect();
        serde_json::from_value(serde_json::json!({
            "id": 1, "name": connector, "make": "Acme", "model": connector, "serial": "0",
            "active": true, "dpms": true, "primary": false, "scale": scale, "transform": "normal",
            "modes": modes,
            "current_mode": {"width": width, "height": 1080, "refresh": 60000},
            "rect": {"x": x, "y": 0, "width": width, "height": 1080}
        }))
        .unwrap()
    }

    fn state(outputs: &[Output]) -> (Vec<Monitor>, Vec<LogicalMonitor>) {
        DisplayManager::monitors_of(outputs)
    }

    /// A manager that has stored `outputs`, and the state reported for them.
    fn reported(outputs: &[Output]) -> (DisplayManager, DisplayManager) {
        let mut manager = DisplayManager {
            serial: 0,
            monitors: Vec::new(),
            logical_monitors: Vec::new(),
            properties: DisplayManagerProperties::new(),
        };
        let (monitors, logical_monitors) = state(outputs);
        assert!(manager.update(monitors, logical_monitors));
        let last = manager.report_choosing(None, None);
        (manager, last)
    }

    /// Report the manager's state after `last`, check that the serial moved
    /// on, and that it stays while nothing changes. Returns the new report.
    fn serial_moves(manager: &mut DisplayManager, last: &DisplayManager) -> DisplayManager {
        let next = manager.report_choosing(None, Some(last));
        assert_ne!(next.serial, last.serial);
        assert_eq!(
            manager.report_choosing(None, Some(&next)).serial,
            next.serial
        );
        next
    }

    /// The models of the monitors, which [`sway_output`] names after the
    /// connector.
    fn connectors(manager: &DisplayManager) -> Vec<String> {
        manager
            .monitors
            .iter()
            .map(|m| m.get_dpy_name().split(' ').nth(1).unwrap().to_string())
            .collect()
    }

    fn dp1() -> Output {
        sway_output("DP-1", 0, 1.0, 1920)
    }

    fn dp2() -> Output {
        sway_output("DP-2", 1920, 1.0, 1920)
    }

    #[test]
    fn an_unplugged_monitor_is_noticed() {
        let (mut manager, last) = reported(&[dp1(), dp2()]);
        let (monitors, logical_monitors) = state(&[dp1()]);
        assert!(manager.update(monitors, logical_monitors));
        assert_eq!(connectors(&manager), ["DP-1"]);
        assert_eq!(manager.logical_monitors.len(), 1);
        serial_moves(&mut manager, &last);
    }

    #[test]
    fn a_plugged_in_monitor_is_noticed() {
        let (mut manager, last) = reported(&[dp1()]);
        let (monitors, logical_monitors) = state(&[dp1(), dp2()]);
        assert!(manager.update(monitors, logical_monitors));
        assert_eq!(connectors(&manager), ["DP-1", "DP-2"]);
        serial_moves(&mut manager, &last);
    }

    #[test]
    fn an_unplugged_disabled_monitor_is_noticed() {
        // A disabled output has a monitor but no logical monitor, so only the
        // monitors tell its removal apart.
        let disabled_dp2 = || {
            let mut output = dp2();
            output.active = false;
            output
        };
        let (mut manager, last) = reported(&[dp1(), disabled_dp2()]);
        assert_eq!(manager.logical_monitors.len(), 1);
        let (monitors, logical_monitors) = state(&[dp1(), disabled_dp2()]);
        assert_eq!(logical_monitors.len(), 1);
        assert!(!manager.update(monitors, logical_monitors));
        let (monitors, logical_monitors) = state(&[dp1()]);
        assert!(manager.update(monitors, logical_monitors));
        assert_eq!(connectors(&manager), ["DP-1"]);
        serial_moves(&mut manager, &last);
    }

    #[test]
    fn the_outputs_at_startup_are_the_first_state() {
        let mut manager = DisplayManager {
            serial: 0,
            monitors: Vec::new(),
            logical_monitors: Vec::new(),
            properties: DisplayManagerProperties::new(),
        };
        let (monitors, logical_monitors) = state(&[dp1(), dp2()]);
        manager.start_with(monitors, logical_monitors);
        assert_eq!(connectors(&manager), ["DP-1", "DP-2"]);
        assert_eq!(manager.logical_monitors.len(), 2);
        // The first report comes at the first serial.
        let last = manager.report_choosing(None, None);
        assert_eq!(last.serial, 0);
        // The watcher's first look finds nothing new to report.
        let (monitors, logical_monitors) = state(&[dp1(), dp2()]);
        assert!(!manager.update(monitors, logical_monitors));
        assert_eq!(manager.report_choosing(None, Some(&last)).serial, 0);
        // Later changes are reported as before.
        let (monitors, logical_monitors) = state(&[dp1()]);
        assert!(manager.update(monitors, logical_monitors));
        serial_moves(&mut manager, &last);
    }

    #[test]
    fn a_new_primary_alone_is_reported() {
        let with_primary = |outputs: &[Output], primary: &str| {
            let (monitors, logical_monitors) = state(outputs);
            let mut manager = DisplayManager {
                serial: 0,
                monitors,
                logical_monitors,
                properties: DisplayManagerProperties::new(),
            };
            manager.mark_primary(Some(primary));
            manager
        };
        let before = with_primary(&[dp1(), dp2()], "DP-1");
        assert!(reports_alike(
            &before,
            &with_primary(&[dp1(), dp2()], "DP-1")
        ));
        // The logical monitors compare equal, but the panel shows the
        // primary: an Apply that only moves it must be reported.
        let moved = with_primary(&[dp1(), dp2()], "DP-2");
        assert_eq!(before.logical_monitors, moved.logical_monitors);
        assert!(!reports_alike(&before, &moved));
        let scaled = with_primary(&[dp1(), sway_output("DP-2", 1920, 2.0, 1920)], "DP-1");
        assert!(!reports_alike(&before, &scaled));
        let mut next = with_primary(&[dp1(), dp2()], "DP-1");
        next.serial = 1;
        assert!(!reports_alike(&before, &next));
    }

    #[test]
    fn the_same_outputs_in_another_order_are_no_change() {
        let (mut manager, last) = reported(&[dp1(), dp2()]);
        let (monitors, logical_monitors) = state(&[dp2(), dp1()]);
        assert!(!manager.update(monitors, logical_monitors));
        assert_eq!(
            manager.report_choosing(None, Some(&last)).serial,
            last.serial
        );
    }

    #[test]
    fn a_new_layout_or_mode_moves_the_serial_on() {
        let (mut manager, mut last) = reported(&[dp1(), dp2()]);
        for changed in [
            sway_output("DP-2", 0, 1.0, 1920),    // moved
            sway_output("DP-2", 1920, 2.0, 1920), // scaled
            sway_output("DP-2", 1920, 2.0, 1280), // another mode
        ] {
            let (monitors, logical_monitors) = state(&[dp1(), changed]);
            assert!(manager.update(monitors, logical_monitors));
            last = serial_moves(&mut manager, &last);
        }
    }

    #[test]
    fn each_turn_of_the_laptop_panel_moves_the_serial_on() {
        let panel = |transform: &str| {
            let mut output = sway_output("eDP-1", 1920, 1.0, 1920);
            output.transform = Some(transform.to_string());
            if transform == "90" || transform == "270" {
                output.rect.width = 1080;
                output.rect.height = 1920;
            }
            output
        };
        let (mut manager, mut last) = reported(&[dp1(), panel("normal")]);
        // Turned left up, right up, bottom up and back, as the sensor asks.
        for transform in ["270", "90", "180", "normal"] {
            let (monitors, logical_monitors) = state(&[dp1(), panel(transform)]);
            assert!(manager.update(monitors, logical_monitors));
            last = serial_moves(&mut manager, &last);
        }
    }

    #[test]
    fn the_serial_moves_on_when_the_change_is_reported() {
        let (mut manager, last) = reported(&[dp1(), dp2()]);
        let (monitors, logical_monitors) = state(&[dp1(), sway_output("DP-2", 1920, 2.0, 1920)]);
        assert!(manager.update(monitors, logical_monitors));
        // Not yet reported: the serial last reported is still the one.
        assert_eq!(manager.serial, last.serial);
        serial_moves(&mut manager, &last);
    }

    #[test]
    fn a_change_undone_before_it_is_reported_keeps_the_serial() {
        let (mut manager, last) = reported(&[dp1(), dp2()]);
        let (monitors, logical_monitors) = state(&[dp1(), sway_output("DP-2", 1920, 2.0, 1920)]);
        assert!(manager.update(monitors, logical_monitors));
        let (monitors, logical_monitors) = state(&[dp1(), dp2()]);
        assert!(manager.update(monitors, logical_monitors));
        assert_eq!(
            manager.report_choosing(None, Some(&last)).serial,
            last.serial
        );
    }

    #[test]
    fn another_mode_list_is_a_change() {
        // The current mode and the layout stay; only the list of modes
        // changes: a mode that is not current is added, then the modes
        // are listed in another order.
        let (mut manager, mut last) = reported(&[dp1(), dp2()]);
        for changed in [
            sway_output_with_modes("DP-2", 1920, 1.0, 1920, &[1920, 1280, 1024]),
            sway_output_with_modes("DP-2", 1920, 1.0, 1920, &[1024, 1280, 1920]),
        ] {
            let (monitors, logical_monitors) = state(&[dp1(), changed]);
            assert!(manager.update(monitors, logical_monitors));
            last = serial_moves(&mut manager, &last);
        }
    }

    #[test]
    fn the_reported_primary_alone_is_a_change() {
        let (mut manager, _) = reported(&[dp1(), dp2()]);
        let last = manager.report_choosing(Some("DP-1"), None);
        let next = manager.report_choosing(Some("DP-2"), Some(&last));
        assert_ne!(next.serial, last.serial);
        assert_eq!(
            manager.report_choosing(Some("DP-2"), Some(&next)).serial,
            next.serial
        );
    }

    #[test]
    fn sways_primary_flag_alone_is_no_change() {
        let (mut manager, last) = reported(&[dp1(), dp2()]);
        let mut flagged = dp2();
        flagged.primary = true;
        let (monitors, logical_monitors) = state(&[dp1(), flagged]);
        assert!(!manager.update(monitors, logical_monitors));
        assert_eq!(
            manager.report_choosing(None, Some(&last)).serial,
            last.serial
        );
    }

    #[test]
    fn a_mode_change_is_always_noticed() {
        // When changes were compared in HashSets, each with new random keys,
        // a monitor in another mode that compared equal but hashed
        // differently was missed whenever the two hashes happened to match
        // closely enough (about 1 in 128).
        for _ in 0..1000 {
            let (mut manager, last) = reported(&[dp1()]);
            let (monitors, logical_monitors) = state(&[sway_output("DP-1", 0, 1.0, 1280)]);
            assert!(manager.update(monitors, logical_monitors));
            assert_ne!(
                manager.report_choosing(None, Some(&last)).serial,
                last.serial
            );
        }
    }

    #[test]
    fn outputs_that_swap_places_are_a_change() {
        let (mut manager, last) = reported(&[dp1(), dp2()]);
        let (monitors, logical_monitors) = state(&[
            sway_output("DP-1", 1920, 1.0, 1920),
            sway_output("DP-2", 0, 1.0, 1920),
        ]);
        assert!(manager.update(monitors, logical_monitors));
        serial_moves(&mut manager, &last);
        let (monitors, logical_monitors) = state(&[
            sway_output("DP-1", 1920, 1.0, 1920),
            sway_output("DP-2", 0, 1.0, 1920),
        ]);
        assert!(!manager.update(monitors, logical_monitors));
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    /// Two 1920x1080 monitors, DP-1 and DP-2.
    fn monitors() -> Vec<Monitor> {
        let outputs: Vec<Output> = ["DP-1", "DP-2"]
            .iter()
            .map(|connector| {
                serde_json::from_value(serde_json::json!({
                    "id": 1, "name": connector, "make": "Acme", "model": connector,
                    "serial": "0", "active": true, "dpms": true, "primary": false,
                    "scale": 1.0, "transform": "normal",
                    "modes": [{"width": 1920, "height": 1080, "refresh": 60000}],
                    "current_mode": {"width": 1920, "height": 1080, "refresh": 60000},
                    "rect": {"x": 0, "y": 0, "width": 1920, "height": 1080}
                }))
                .unwrap()
            })
            .collect();
        DisplayManager::monitors_of(&outputs).0
    }

    /// A logical monitor at (`x`, `y`) showing `connectors` at 1920x1080.
    fn logical(x: i32, y: i32, scale: f64, transform: u32, connectors: &[&str]) -> MonitorApply {
        let monitors: Vec<_> = connectors
            .iter()
            .map(|c| serde_json::json!([c, "1920x1080@60Hz", {}]))
            .collect();
        serde_json::from_value(serde_json::json!({
            "x_pos": x, "y_pos": y, "scale": scale, "transform": transform,
            "primary": true, "monitors": monitors
        }))
        .unwrap()
    }

    /// `logical`, primary or not.
    fn primary(logical: &MonitorApply, primary: bool) -> MonitorApply {
        let mut value = serde_json::to_value(logical).unwrap();
        value["primary"] = serde_json::json!(primary);
        serde_json::from_value(value).unwrap()
    }

    /// Check `config` with its first logical monitor primary.
    fn check(config: &[MonitorApply]) -> Result<(), String> {
        let config: Vec<MonitorApply> = config
            .iter()
            .enumerate()
            .map(|(i, logical)| primary(logical, i == 0))
            .collect();
        verify_layout(&config, &monitors()).map_err(|e| e.to_string())
    }

    #[test]
    fn extreme_positions_are_refused() {
        for (x, y) in [(i32::MAX, 0), (0, i32::MAX), (i32::MAX, i32::MAX)] {
            assert!(check(&[logical(x, y, 1.0, 0, &["DP-1"])]).is_err());
        }
        assert!(check(&[
            logical(0, 0, 1.0, 0, &["DP-1"]),
            logical(i32::MAX, 0, 1.0, 0, &["DP-2"]),
        ])
        .is_err());
    }

    #[test]
    fn valid_layouts_are_accepted() {
        check(&[logical(0, 0, 1.0, 0, &["DP-1"])]).unwrap();
        check(&[
            logical(0, 0, 1.0, 0, &["DP-1"]),
            logical(1920, 0, 1.0, 0, &["DP-2"]),
        ])
        .unwrap();
        // Stacked, with only part of an edge shared.
        check(&[
            logical(0, 0, 1.0, 0, &["DP-1"]),
            logical(960, 1080, 1.0, 0, &["DP-2"]),
        ])
        .unwrap();
        // Scaled and rotated: 960x540 and 1080x1920 logical pixels.
        check(&[
            logical(0, 0, 2.0, 0, &["DP-1"]),
            logical(960, 0, 1.0, 1, &["DP-2"]),
        ])
        .unwrap();
    }

    #[test]
    fn invalid_layouts_are_refused() {
        let refused = |config: &[MonitorApply], why: &str| {
            let error = check(config).unwrap_err();
            assert!(error.contains(why), "{error} does not say {why}");
        };
        refused(&[], "incomplete");
        refused(
            &[
                logical(0, 0, 1.0, 0, &["DP-1"]),
                logical(1920, 0, 1.0, 0, &["DP-1"]),
            ],
            "twice",
        );
        refused(
            &[
                logical(-1920, 0, 1.0, 0, &["DP-1"]),
                logical(0, 0, 1.0, 0, &["DP-2"]),
            ],
            "position",
        );
        refused(
            &[
                logical(0, 0, 1.0, 0, &["DP-1"]),
                logical(1000, 0, 1.0, 0, &["DP-2"]),
            ],
            "overlap",
        );
        refused(
            &[
                logical(0, 0, 1.0, 0, &["DP-1"]),
                logical(2000, 0, 1.0, 0, &["DP-2"]),
            ],
            "adjacent",
        );
        // Touching only at a corner.
        refused(
            &[
                logical(0, 0, 1.0, 0, &["DP-1"]),
                logical(1920, 1080, 1.0, 0, &["DP-2"]),
            ],
            "adjacent",
        );
        refused(&[logical(100, 0, 1.0, 0, &["DP-1"])], "offset");
    }

    /// The primary GetCurrentState reports for these sway outputs: the
    /// connector, mode width and connector type of each.
    fn reported_primary(outputs: &[(&str, i32)], chosen: Option<&str>) -> String {
        let outputs: Vec<Output> = outputs
            .iter()
            .map(|(connector, width)| {
                serde_json::from_value(serde_json::json!({
                    "id": 1, "name": connector, "make": "Acme", "model": connector,
                    "serial": "0", "active": true, "dpms": true, "primary": false,
                    "scale": 1.0, "transform": "normal",
                    "modes": [{"width": width, "height": 1080, "refresh": 60000}],
                    "current_mode": {"width": width, "height": 1080, "refresh": 60000},
                    "rect": {"x": 0, "y": 0, "width": width, "height": 1080}
                }))
                .unwrap()
            })
            .collect();
        let (monitors, logical_monitors) = DisplayManager::monitors_of(&outputs);
        let mut manager = DisplayManager {
            serial: 0,
            monitors,
            logical_monitors,
            properties: DisplayManagerProperties::new(),
        };
        manager.mark_primary(chosen);
        let primaries: Vec<&str> = manager
            .logical_monitors
            .iter()
            .filter(|logical| serde_json::to_value(logical).unwrap()["primary"] == true)
            .map(|logical| logical.connector())
            .collect();
        assert_eq!(primaries.len(), 1, "{primaries:?}");
        primaries[0].to_string()
    }

    #[test]
    fn one_primary_is_always_reported() {
        let outputs = [("DP-1", 1920), ("eDP-1", 1280), ("DP-2", 2560)];
        assert_eq!(reported_primary(&outputs, Some("DP-1")), "DP-1");
        // No choice, or a monitor that isn't there: the laptop panel.
        assert_eq!(reported_primary(&outputs, None), "eDP-1");
        assert_eq!(reported_primary(&outputs, Some("HDMI-1")), "eDP-1");
        // No laptop panel: the largest mode, the first of them on a tie.
        assert_eq!(
            reported_primary(&[("DP-1", 1920), ("DP-2", 2560)], None),
            "DP-2"
        );
        assert_eq!(
            reported_primary(&[("DP-1", 1920), ("DP-2", 1920)], None),
            "DP-1"
        );
    }

    #[test]
    fn exactly_one_primary() {
        let pair = |first: bool, second: bool| {
            let config = [
                primary(&logical(0, 0, 1.0, 0, &["DP-1"]), first),
                primary(&logical(1920, 0, 1.0, 0, &["DP-2"]), second),
            ];
            verify_layout(&config, &monitors()).map_err(|e| e.to_string())
        };
        pair(false, true).unwrap();
        assert!(pair(false, false).unwrap_err().contains("missing primary"));
        assert!(pair(true, true).unwrap_err().contains("multiple primary"));
    }
}

impl Confirmation {
    /// Show the prompt and wait for the answer, the timeout or a newer
    /// change. Keep saves the change; Escape or the timeout reverts it.
    /// `ready` is sent once the prompt is on screen with the keyboard, or
    /// dropped if it can't be shown, in which case only the timeout applies.
    async fn run(self, mut cancel: oneshot::Receiver<()>, ready: oneshot::Sender<()>) {
        let mut ready = Some(ready);
        let mut prompt = spawn_prompt(&self.output, self.deadline);
        let mut lines = prompt
            .as_mut()
            .and_then(|child| child.stdout.take())
            .map(|stdout| BufReader::new(stdout).lines());
        let keep = loop {
            let line = async {
                match lines.as_mut() {
                    Some(lines) => lines.next_line().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                line = line => match line {
                    Ok(Some(line)) if line.trim() == "ready" => {
                        if let Some(ready) = ready.take() {
                            let _ = ready.send(());
                        }
                    }
                    Ok(Some(line)) => match confirm::Answer::from_line(&line) {
                        Some(answer) => break answer == confirm::Answer::Keep,
                        None => warn!("Unexpected output from the confirmation prompt: {line}"),
                    },
                    // The prompt is gone without an answer.
                    Ok(None) | Err(_) => {
                        lines = None;
                        ready = None;
                    }
                },
                _ = tokio::time::sleep_until(self.deadline) => {
                    info!("The configuration was not confirmed in time");
                    break false;
                }
                // A newer change replaced this one: dropping the prompt closes it.
                _ = &mut cancel => return,
            }
        };
        if let Some(mut child) = prompt {
            let _ = child.kill().await;
        }
        let turn = CHANGE_TURN.lock().await;
        {
            let mut pending = PENDING.lock().await;
            if pending.as_ref().map(|p| p.id) != Some(self.id) {
                return;
            }
            *pending = None;
        }
        let state = self.manager.lock().await.clone();
        let before = reported_state(state.clone(), &self.primary).await;
        if keep {
            info!("Configuration kept: saving profile {}", self.profile_name);
            if let Err(e) = save_profile(&state, &self.profile_name, &self.profile_buf).await {
                error!("Error saving the kept configuration: {e}");
            }
            // The X11 session reads GNOME's monitors.xml.
            monitors_xml::record_kept_layout(&self.layout, &self.monitors);
        } else {
            info!("Configuration not kept: reverting");
            if let Err(e) = run_sway(&self.sway_connection, &self.previous).await {
                error!("Error reverting the configuration: {e}");
            }
            // The configuration from before may show the laptop panel in
            // another orientation than the device is held now, as GNOME's
            // revert takes care of.
            let has_laptop_panel = self.manager.lock().await.has_laptop_panel();
            if has_laptop_panel {
                let state = *self.orientation.borrow();
                DisplayManager::orient_panel(&self.manager, &self.sway_connection, &state).await;
            }
            *self.primary.lock().await = self.previous_primary;
            let outputs = self.sway_connection.lock().await.get_outputs().await;
            let mut manager_obj = self.manager.lock().await;
            match outputs {
                Ok(outputs) => {
                    let (monitors, logical_monitors) =
                        manager_obj.state_with_modes_of(&outputs).await;
                    manager_obj.update(monitors, logical_monitors);
                }
                Err(e) => error!("Error getting output information from sway: {e}"),
            }
        }
        display_event();
        let after = self.manager.lock().await.clone();
        let changed = !reports_alike(&reported_state(after, &self.primary).await, &before);
        drop(turn);
        // Keeping a change, or reverting one that changed nothing, changes
        // nothing that GetCurrentState reports.
        if changed {
            if let Err(e) = DisplayManager::emit_monitors_changed().await {
                error!("Error emitting MonitorsChanged: {e}");
            }
        }
    }
}

/// Start the prompt (see [`confirm`]) on `output`, counting down to
/// `deadline`.
fn spawn_prompt(output: &str, deadline: Instant) -> Option<tokio::process::Child> {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            error!("Cannot show the confirmation prompt: {e}");
            return None;
        }
    };
    let left = deadline.saturating_duration_since(Instant::now());
    match tokio::process::Command::new(exe)
        .arg(confirm::PROMPT_ARG)
        .arg(output)
        .arg(left.as_millis().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => Some(child),
        Err(e) => {
            error!("Cannot show the confirmation prompt: {e}");
            None
        }
    }
}

/// The sway commands that bring `outputs` back: the active ones first, with
/// their mode, position, scale and transform as sway reports them, then the
/// others disabled.
fn restore_commands(outputs: &[Output]) -> Vec<String> {
    let mut enable = Vec::new();
    let mut disable = Vec::new();
    for output in outputs {
        if !output.active {
            disable.push(format!("output \"{}\" disable", output.name));
            continue;
        }
        enable.push(enable_command(
            output,
            output.transform.as_deref().unwrap_or("normal"),
        ));
    }
    enable.extend(disable);
    enable
}

/// The sway command that keeps the active `output` as it is, with its mode,
/// position and scale as sway reports them, in the sway transform
/// `transform`.
fn enable_command(output: &Output, transform: &str) -> String {
    let mut command = format!("output \"{}\" enable", output.name);
    if let Some(mode) = &output.current_mode {
        if mode.refresh > 0 {
            command.push_str(&format!(
                " mode {}x{}@{}Hz",
                mode.width,
                mode.height,
                mode.refresh as f64 / 1000.0
            ));
        } else {
            command.push_str(&format!(" mode {}x{}", mode.width, mode.height));
        }
    }
    command.push_str(&format!(
        " position {} {} scale {} transform {}",
        output.rect.x,
        output.rect.y,
        output.scale.unwrap_or(1.0),
        transform
    ));
    command
}

/// The sway commands that turn the laptop panel among `outputs` to
/// `transform`, or None if there is no laptop panel, it is off, or it shows
/// `transform` already. As in GNOME, nothing but the panel's transform
/// changes: the panel keeps its mode, scale and top-left corner, and the
/// other active outputs are kept where and as they are (sway would otherwise
/// move the outputs it places itself when the panel's size changes). They
/// come first, so that the panel turns last.
fn rotation_commands(outputs: &[Output], transform: MonitorTransform) -> Option<Vec<String>> {
    let panel = outputs
        .iter()
        .find(|output| monitor::is_laptop_panel(&output.name))?;
    if !panel.active || MonitorTransform::from_sway(&panel.transform) == transform {
        return None;
    }
    let mut commands: Vec<String> = outputs
        .iter()
        .filter(|output| output.active && output.name != panel.name)
        .map(|output| enable_command(output, output.transform.as_deref().unwrap_or("normal")))
        .collect();
    commands.push(enable_command(panel, transform.to_sway()));
    Some(commands)
}

/// Run `commands` in sway, in order, as one IPC request.
async fn run_sway(sway: &Mutex<Connection>, commands: &[String]) -> Result<(), String> {
    if commands.is_empty() {
        return Ok(());
    }
    let joined = commands.join("; ");
    debug!("sway: {joined}");
    let results = sway
        .lock()
        .await
        .run_command(&joined)
        .await
        .map_err(|e| e.to_string())?;
    for result in results {
        result.map_err(|e| format!("{e} ({joined})"))?;
    }
    Ok(())
}

/// The output to show the prompt on: the focused one if it is on, else the
/// first output that is on.
async fn prompt_output(sway: &Mutex<Connection>) -> String {
    let outputs = match sway.lock().await.get_outputs().await {
        Ok(outputs) => outputs,
        Err(e) => {
            error!("Error getting outputs from sway: {e}");
            return String::new();
        }
    };
    let active = || outputs.iter().filter(|o| o.active);
    active()
        .find(|o| o.focused)
        .or_else(|| active().next())
        .map(|o| o.name.clone())
        .unwrap_or_default()
}

/// Write `contents` as profile `name` in the profiles directory `dir`, so
/// that kanshi, and the checks on the profiles, find either the whole old
/// profile or the whole new one, never part of one: a full disk or a crash
/// in the middle of writing leaves the old profile as it was.
///
/// The contents go to a hidden file in `dir` first, which then replaces the
/// profile. kanshi includes `profiles/*`, which leaves out hidden files.
fn write_profile(dir: &Path, name: &str, contents: &[u8]) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let temporary = dir.join(format!(".{name}.{}", std::process::id()));
    let written = fs::File::create(&temporary)
        .and_then(|mut file| {
            file.write_all(contents)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&temporary, dir.join(name)));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// Save a kept configuration as kanshi profile `profile_name`, and have
/// kanshi load it.
async fn save_profile(
    manager_obj: &DisplayManager,
    profile_name: &str,
    profile_buf: &[u8],
) -> zbus::fdo::Result<()> {
    let kanshi_paths = get_kanshi_paths().await?;
    let _profiles = KANSHI_PROFILES.lock().await;
    write_profile(&kanshi_paths.profiles, profile_name, profile_buf)
        .map_err(|e| zbus::fdo::Error::IOError(e.to_string()))?;
    remove_superseded_profile(&kanshi_paths, manager_obj, profile_name);
    // A profile kanshi refuses, such as one an earlier version wrote for
    // these monitors, would still keep kanshi from loading any profile.
    set_aside_invalid_profiles(&kanshi_paths).await;
    hold_profiles_for_other_monitors(&kanshi_paths, &connected_outputs(&manager_obj.monitors));
    if let Err(e) = reload_kanshi().await {
        error!("Error reloading kanshi configuration: {e}");
    }
    Ok(())
}

#[cfg(test)]
mod confirm_tests {
    use super::*;

    fn outputs() -> Vec<Output> {
        serde_json::from_str(
            r#"[{"id": 3, "name": "HEADLESS-1", "make": "Unknown", "model": "Unknown",
                 "serial": "Unknown", "active": true, "dpms": true, "primary": false,
                 "scale": 2.0, "transform": "90", "modes": [],
                 "current_mode": {"width": 1024, "height": 768, "refresh": 60000},
                 "rect": {"x": 80, "y": 120, "width": 384, "height": 512}},
                {"id": 4, "name": "HEADLESS-2", "make": "Unknown", "model": "Unknown",
                 "serial": "Unknown", "active": false, "dpms": false, "primary": false,
                 "modes": [], "rect": {"x": 0, "y": 0, "width": 0, "height": 0}}]"#,
        )
        .unwrap()
    }

    #[test]
    fn restore_commands_replay_the_outputs_as_sway_reports_them() {
        assert_eq!(
            restore_commands(&outputs()),
            [
                "output \"HEADLESS-1\" enable mode 1024x768@60Hz position 80 120 scale 2 transform 90",
                "output \"HEADLESS-2\" disable",
            ]
        );
    }

    #[test]
    fn sway_commands_disable_the_outputs_left_out() {
        let outputs = outputs();
        let (monitors, _) = DisplayManager::monitors_of(&outputs);
        let manager = DisplayManager {
            serial: 0,
            monitors,
            logical_monitors: Vec::new(),
            properties: DisplayManagerProperties::new(),
        };
        let config: Vec<MonitorApply> = serde_json::from_str(
            r#"[{"x_pos": 0, "y_pos": 0, "scale": 1.0, "transform": 3, "primary": false,
                 "monitors": [["HEADLESS-1", "1024x768@60Hz", {}]]}]"#,
        )
        .unwrap();
        assert_eq!(
            manager.sway_commands(&config),
            [
                "output \"HEADLESS-1\" enable mode 1024x768@60Hz position 0 0 scale 1 transform 90",
                "output \"HEADLESS-2\" disable",
            ]
        );
    }

    /// A laptop panel at the right of an external monitor, and a second
    /// external monitor that is off.
    fn laptop_outputs(panel_active: bool, panel_transform: &str) -> Vec<Output> {
        serde_json::from_value(serde_json::json!([
            {"id": 3, "name": "DP-1", "make": "Acme", "model": "M1", "serial": "1",
             "active": true, "dpms": true, "primary": false, "scale": 1.0, "transform": "normal",
             "modes": [], "current_mode": {"width": 1280, "height": 720, "refresh": 0},
             "rect": {"x": 0, "y": 0, "width": 1280, "height": 720}},
            {"id": 4, "name": "eDP-1", "make": "BOE", "model": "P1", "serial": "2",
             "active": panel_active, "dpms": panel_active, "primary": false, "scale": 1.5,
             "transform": panel_transform, "modes": [],
             "current_mode": {"width": 1920, "height": 1080, "refresh": 60000},
             "rect": {"x": 1280, "y": 0, "width": 1280, "height": 720}},
            {"id": 5, "name": "HDMI-A-1", "make": "Acme", "model": "M2", "serial": "3",
             "active": false, "dpms": false, "primary": false,
             "modes": [], "rect": {"x": 0, "y": 0, "width": 0, "height": 0}}
        ]))
        .unwrap()
    }

    #[test]
    fn rotation_turns_only_the_laptop_panel() {
        assert_eq!(
            rotation_commands(&laptop_outputs(true, "normal"), MonitorTransform::Left).unwrap(),
            [
                "output \"DP-1\" enable mode 1280x720 position 0 0 scale 1 transform normal",
                "output \"eDP-1\" enable mode 1920x1080@60Hz position 1280 0 scale 1.5 transform 270",
            ]
        );
        assert_eq!(
            rotation_commands(&laptop_outputs(true, "270"), MonitorTransform::Right)
                .unwrap()
                .last()
                .unwrap(),
            "output \"eDP-1\" enable mode 1920x1080@60Hz position 1280 0 scale 1.5 transform 90"
        );
    }

    #[test]
    fn no_rotation_when_unneeded_or_impossible() {
        // Already turned that way.
        assert_eq!(
            rotation_commands(&laptop_outputs(true, "180"), MonitorTransform::Down),
            None
        );
        // A panel that is off is left off.
        assert_eq!(
            rotation_commands(&laptop_outputs(false, "normal"), MonitorTransform::Left),
            None
        );
        // No laptop panel.
        let mut outputs = laptop_outputs(true, "normal");
        outputs.retain(|output| output.name != "eDP-1");
        assert_eq!(rotation_commands(&outputs, MonitorTransform::Left), None);
    }
}
