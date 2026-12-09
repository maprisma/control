//! When the icon colours must be read again: cheap stat stamps of the desktop's theme files
//! (checked every poll, parsed only after a change) and the portal's `SettingChanged` signal
//! for the colour scheme, instead of re-reading everything on a timer.
use maprisma_kit::look::Desktop;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

/// inode, size and mtime (s, ns) of a file or directory; `None` while it is missing.
pub type Stamp = Option<(u64, u64, i64, i64)>;

pub fn stamp(path: &Path) -> Stamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.ino(), meta.size(), meta.mtime(), meta.mtime_nsec()))
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    match std::env::var_os(var).map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        _ => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(fallback),
    }
}

/// The files (or, for cosmic-config, the directories its atomic writes rename into) that
/// `icon::colors` reads on this desktop.
pub fn theme_paths(desktop: Desktop) -> Vec<PathBuf> {
    match desktop {
        Desktop::Hyprland => vec![xdg("XDG_STATE_HOME", ".local/state").join("maprisma-shell/scheme.json")],
        Desktop::Kde => vec![xdg("XDG_CONFIG_HOME", ".config").join("kdeglobals")],
        Desktop::Cosmic => {
            let cosmic = xdg("XDG_CONFIG_HOME", ".config").join("cosmic");
            // Directories catch atomic writes (rename), the files catch writes in place.
            [
                "Mode/v1", "Mode/v1/is_dark", "Dark/v1", "Dark/v1/success", "Light/v1",
                "Light/v1/success", "Dark.Builder/v1", "Light.Builder/v1",
            ]
            .iter()
            .map(|entry| {
                let (name, rest) = entry.split_once('/').unwrap_or((entry, ""));
                cosmic.join(format!("com.system76.CosmicTheme.{name}")).join(rest)
            })
            .collect()
        }
        _ => vec![],
    }
}

/// Remembers the stamps of the theme paths; `changed` is true after any of them changed.
pub struct ThemeWatch {
    paths: Vec<PathBuf>,
    stamps: Vec<Stamp>,
}

impl ThemeWatch {
    pub fn new(paths: Vec<PathBuf>) -> Self {
        let stamps = paths.iter().map(|p| stamp(p)).collect();
        Self { paths, stamps }
    }
    pub fn changed(&mut self) -> bool {
        let stamps: Vec<Stamp> = self.paths.iter().map(|p| stamp(p)).collect();
        if stamps == self.stamps {
            return false;
        }
        self.stamps = stamps;
        true
    }
}

/// Sends `()` whenever the portal reports an appearance change (colour scheme, accent) or
/// the portal service (re)appears on the bus.
/// False when the signal could not be subscribed: then the caller reads on a timer.
pub async fn portal_changes(connection: zbus::Connection, tx: mpsc::Sender<()>) -> bool {
    use futures_util::StreamExt;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.portal.Settings")
        .and_then(|b| b.member("SettingChanged"))
        .and_then(|b| b.path("/org/freedesktop/portal/desktop"))
        .and_then(|b| b.arg(0, "org.freedesktop.appearance"))
        .map(|b| b.build());
    let Ok(rule) = rule else { return false };
    let Ok(mut stream) = zbus::MessageStream::for_match_rule(rule, &connection, Some(16)).await
    else {
        return false;
    };
    // A portal starting after us (slow activation at login) sends no SettingChanged, and the
    // first read may have timed out meanwhile: its appearance asks for a read too.
    if let Ok(mut portal) = maprisma_kit_tray::watch::NameWatch::new(&connection, "org.freedesktop.portal.Desktop").await {
        portal.owner().await;
        let tx = tx.clone();
        tokio::spawn(async move {
            loop {
                if portal.next().await.is_some() && tx.send(()).await.is_err() {
                    return;
                }
            }
        });
    }
    tokio::spawn(async move {
        while stream.next().await.is_some() {
            if tx.send(()).await.is_err() {
                return;
            }
        }
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_gate_the_colour_read() {
        let dir = std::env::temp_dir().join(format!("tray-theme-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("scheme.json");
        let _ = std::fs::remove_file(&file);
        let mut watch = ThemeWatch::new(vec![file.clone()]);
        assert!(!watch.changed(), "nothing there, nothing changed");
        std::fs::write(&file, "{\"a\":1}").unwrap();
        assert!(watch.changed(), "file appeared");
        assert!(!watch.changed(), "unchanged: no read");
        // Same size and mtime, but replaced by rename (new inode), as theme tools write.
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        let temp = dir.join("scheme.json.tmp");
        std::fs::write(&temp, "{\"a\":2}").unwrap();
        std::fs::File::options().write(true).open(&temp).unwrap().set_modified(modified).unwrap();
        std::fs::rename(&temp, &file).unwrap();
        assert!(watch.changed(), "new inode");
        // Rewritten in place with a later mtime.
        std::fs::write(&file, "{\"a\":3}").unwrap();
        let later = modified + std::time::Duration::from_secs(5);
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(later).unwrap();
        assert!(watch.changed(), "new mtime");
        assert!(!watch.changed());
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(watch.changed(), "file gone");
    }

    /// A portal that starts after the tray (slow activation at login) sends no SettingChanged:
    /// its appearance must still trigger a fresh read.
    #[tokio::test(flavor = "current_thread")]
    async fn a_portal_that_starts_later_triggers_a_read() {
        let Ok(mut daemon) = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(std::process::Stdio::piped())
            .spawn()
        else {
            return;
        };
        let mut address = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(daemon.stdout.take().unwrap()),
            &mut address,
        )
        .unwrap();
        let connect = || async {
            zbus::connection::Builder::address(address.trim()).unwrap().build().await.unwrap()
        };
        let tray = connect().await;
        let (tx, mut rx) = mpsc::channel(4);
        assert!(portal_changes(tray, tx).await);
        let portal = connect().await;
        portal.request_name("org.freedesktop.portal.Desktop").await.unwrap();
        let read = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv()).await;
        let _ = daemon.kill();
        let _ = daemon.wait();
        assert!(matches!(read, Ok(Some(()))), "no read after the portal appeared");
    }

    #[test]
    fn paths_per_desktop() {
        assert!(theme_paths(Desktop::Hyprland)[0].ends_with("maprisma-shell/scheme.json"));
        assert!(theme_paths(Desktop::Kde)[0].ends_with("kdeglobals"));
        assert_eq!(theme_paths(Desktop::Cosmic).len(), 8);
        assert!(theme_paths(Desktop::Cosmic)[1].ends_with("com.system76.CosmicTheme.Mode/v1/is_dark"));
        assert!(theme_paths(Desktop::Other).is_empty());
    }
}
