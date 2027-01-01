//! Names the person's own apps that still run the plugin from before an update.
//!
//! An app loads its plugin when it starts. One that was open while the plugin was
//! replaced goes on with the old one, and nothing else tells the person why the
//! new version doesn't show.

use std::{future::Future, path::Path, time::Duration};

use tokio::time;

use super::{
    connection::{self, Parts, Transport, WireFailure},
    entries::App,
    offered, protocol,
    protocol::Refusal,
    readout::{use_of, Use},
    record::{self, Marker},
    work::{self, app_name, Waiting},
};

#[cfg(test)]
mod tests;

/// The sentence is an extra, so an update waits no longer than this for it.
const LIMIT: Duration = Duration::from_secs(5);

/// The plugin that an open app gets when it starts again.
#[derive(Clone, Copy, Debug)]
pub enum NextPlugin {
    /// An update brought it.
    New,
    /// An undo put it back.
    Earlier,
}

impl NextPlugin {
    fn sentence(self, app: App) -> String {
        let version = match self {
            Self::New => "the new version",
            Self::Earlier => "the version that is back",
        };
        format!(
            "{} is still open. Start it again to use {version}.",
            app_name(app)
        )
    }
}

/// One sentence for each connected app that is open. `connect` is awaited only if
/// the person has connected an app. Whatever stands in the way is no failure of
/// the command: its reason goes to `log`, and there is no sentence.
pub async fn still_open<T: Transport>(
    root: &Path,
    terminal: bool,
    plugin: NextPlugin,
    connect: impl Future<Output = Result<T, WireFailure>>,
    log: impl FnOnce(&str),
) -> Vec<String> {
    let look = async {
        let connected = connected(root)?;
        if connected.is_empty() {
            return Ok(Vec::new());
        }
        let mut wire = connect
            .await
            .map_err(|error| connection::refusal(error, false))?;
        open(root, &connected, terminal, &mut wire).await
    };
    let reason = match time::timeout(LIMIT, look).await {
        Ok(Ok(apps)) => return apps.into_iter().map(|app| plugin.sentence(app)).collect(),
        Ok(Err(error)) => error.code,
        Err(_) => format!("no answer within {} seconds", LIMIT.as_secs()),
    };
    log(&format!(
        "could not look which connected apps are open: {reason}"
    ));
    Vec::new()
}

/// The apps that CortexKit's own notes name as connected. Nobody is asked.
fn connected(root: &Path) -> Result<Vec<App>, Refusal> {
    if offered().is_err() {
        return Ok(Vec::new());
    }
    let mut apps = Vec::new();
    for app in [App::OpenCode, App::Pi] {
        if record::marker(root, app)? == Some(Marker::NewPlugin) {
            apps.push(app);
        }
    }
    Ok(apps)
}

async fn open(
    root: &Path,
    connected: &[App],
    terminal: bool,
    wire: &mut impl Transport,
) -> Result<Vec<App>, Refusal> {
    let mut parts = Parts::look_in(wire, terminal).await;
    let inventory = protocol::personal_apps(&mut parts, terminal).await?;
    let mut apps = Vec::new();
    for row in &inventory.apps {
        if let Some(app) = row.app().filter(|app| connected.contains(app)) {
            // The person may have taken the plugin out of the app's settings.
            if use_of(root, app, row)? == Use::Connected {
                apps.push(app);
            }
        }
    }
    let running = work::running(&inventory, &apps, true)?;
    apps.retain(|app| {
        running
            .iter()
            .any(|row| matches!(row, Waiting::Open(open, _) if open == app))
    });
    Ok(apps)
}
