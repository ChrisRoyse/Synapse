//! Where per-user files live on this system.

use std::{env, path::PathBuf};

/// Machine-local data: `%LOCALAPPDATA%`, or `$XDG_STATE_HOME` (`~/.local/state`).
#[must_use]
pub fn local() -> Option<PathBuf> {
    if cfg!(windows) {
        return env::var_os("LOCALAPPDATA").map(PathBuf::from);
    }
    xdg("XDG_STATE_HOME", ".local/state")
}

/// Settings and secrets: `%APPDATA%`, or `$XDG_CONFIG_HOME` (`~/.config`).
#[must_use]
pub fn config() -> Option<PathBuf> {
    if cfg!(windows) {
        return env::var_os("APPDATA").map(PathBuf::from);
    }
    xdg("XDG_CONFIG_HOME", ".config")
}

/// The folder of the user's own Chrome profiles. `SYNAPSE_CHROME_USER_DATA_DIR` names
/// another one, for a Chrome started with its own folder.
#[must_use]
pub fn chrome_user_data() -> Option<PathBuf> {
    if let Some(chosen) = env::var_os("SYNAPSE_CHROME_USER_DATA_DIR") {
        return Some(PathBuf::from(chosen));
    }
    if cfg!(windows) {
        return local().map(|dir| dir.join("Google").join("Chrome").join("User Data"));
    }
    let config = config()?;
    let known = [
        "google-chrome",
        "chromium",
        "BraveSoftware/Brave-Browser",
        "microsoft-edge",
        "vivaldi",
    ];
    let installed = known.iter().find(|name| config.join(name).is_dir());
    Some(config.join(installed.unwrap_or(&known[0])))
}

fn xdg(name: &str, in_home: &str) -> Option<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        // The specification says to ignore relative paths here.
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(in_home)))
}
