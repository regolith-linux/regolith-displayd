use log::error;
use regolith_displayd::{
    color, confirm, night_light, orientation, xwayland, DisplayManager, DisplayServer,
};
use std::{error::Error, sync::Arc};
use swayipc_async::Connection as SwayConection;
use tokio::sync::Mutex;

fn main() -> Result<(), Box<dyn Error>> {
    // The daemon runs itself with these arguments to show the prompt that
    // confirms a persistent display change.
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 4 && args[1] == confirm::PROMPT_ARG {
        let millis = args[3].parse().unwrap_or(0);
        std::process::exit(confirm::run_prompt(&args[2], millis));
    }
    daemon()
}

#[tokio::main]
async fn daemon() -> Result<(), Box<dyn Error>> {
    pretty_env_logger::init();
    // New pointer to Display Manager Object
    let manager = DisplayManager::new().await;
    let manager_ref = Arc::new(Mutex::new(manager));
    let sway_connection = SwayConection::new().await.expect(
        "Unable to connect to sway ipc interface. Make sure sway is running and SWAYSOCK is set",
    );
    let sway_connection_ref = Arc::new(Mutex::new(sway_connection));
    // Follow the accelerometer and the rotation lock, to turn the laptop
    // panel with the device as GNOME does.
    let orientation = orientation::spawn();
    let server = DisplayServer::new(
        Arc::clone(&manager_ref),
        Arc::clone(&sway_connection_ref),
        orientation.clone(),
    )
    .await;
    // Register the outputs with colord and apply their colour profiles, as
    // GNOME's compositor does, without waiting for the bus name.
    color::spawn(server.primary_monitor());
    let primary_source = server.primary_source();
    let primary = server.primary_choice();
    server.run_server().await.unwrap();

    // Apply the color plugin's Night Light temperature, as Mutter does.
    night_light::spawn();

    // Give X programs the primary monitor too, as GNOME does.
    xwayland::spawn(primary_source);

    // Following sway's outputs only stops on an error, typically because
    // sway has gone away. Exit then, instead of serving outdated monitors:
    // the service restarts the daemon, which connects to sway again. The
    // watcher also applies GNOME's monitors.xml at start-up and when the
    // monitors change.
    if let Err(e) = DisplayManager::watch_changes_with_primary(
        manager_ref,
        sway_connection_ref,
        orientation,
        primary,
    )
    .await
    {
        error!("Stopped following sway's outputs: {e}");
    }
    std::process::exit(1);
}
