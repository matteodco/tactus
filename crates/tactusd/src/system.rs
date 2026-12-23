//! Local-display system controls: sysfs backlight brightness and logind power actions.
//!
//! These run strictly on the `tokio` control plane (never `rt-sync`). Blocking sysfs and
//! `systemctl` calls go through `spawn_blocking` in `web.rs`. Power actions rely on the
//! `system/polkit/50-tactus-power.rules` grant for the unprivileged `tactus` account, and
//! brightness writes rely on `tactus` belonging to the `video` group (`provision-debian.sh`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Default Linux backlight class directory.
pub const BACKLIGHT_CLASS_DIR: &str = "/sys/class/backlight";

/// Snapshot of the active backlight device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backlight {
    pub brightness: u32,
    pub max: u32,
    pub min: u32,
}

/// Supported power actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    PowerOff,
    Reboot,
}

impl PowerAction {
    /// Parse the Web UI action name (`poweroff` / `reboot`).
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "poweroff" => Some(Self::PowerOff),
            "reboot" => Some(Self::Reboot),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PowerOff => "poweroff",
            Self::Reboot => "reboot",
        }
    }
}

/// Lowest brightness the UI may request: 10% of `max` (at least `1`), so the local
/// touchscreen can never be dimmed to an unrecoverable black screen.
pub fn min_brightness(max: u32) -> u32 {
    max.div_ceil(10).max(1)
}

fn read_u32(path: &Path) -> io::Result<u32> {
    let raw = fs::read_to_string(path)?;
    raw.trim()
        .parse::<u32>()
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Find the first backlight device (sorted by name) exposing a non-zero `max_brightness`.
pub fn find_backlight(class_dir: &Path) -> Option<PathBuf> {
    let mut devices: Vec<PathBuf> = fs::read_dir(class_dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    devices.sort();
    devices
        .into_iter()
        .find(|dev| read_u32(&dev.join("max_brightness")).is_ok_and(|max| max > 0))
}

/// Read the current brightness of a backlight device.
pub fn read_backlight(dev: &Path) -> io::Result<Backlight> {
    let max = read_u32(&dev.join("max_brightness"))?;
    if max == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "max_brightness is 0",
        ));
    }
    let brightness = read_u32(&dev.join("brightness"))?.min(max);
    Ok(Backlight {
        brightness,
        max,
        min: min_brightness(max),
    })
}

/// Write a brightness value (clamped to `min_brightness..=max`) and return the applied value.
pub fn write_backlight(dev: &Path, value: u32) -> io::Result<u32> {
    let max = read_u32(&dev.join("max_brightness"))?;
    if max == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "max_brightness is 0",
        ));
    }
    let applied = value.clamp(min_brightness(max), max);
    fs::write(dev.join("brightness"), applied.to_string())?;
    Ok(applied)
}

/// Whether power actions are available on this host (Linux with `systemctl`).
pub fn power_supported() -> bool {
    cfg!(target_os = "linux") && Path::new("/usr/bin/systemctl").exists()
}

/// Ask logind (via `systemctl`, authorized by polkit) to power off or reboot the board.
pub fn run_power_action(action: PowerAction) -> io::Result<()> {
    let output = Command::new("/usr/bin/systemctl")
        .args(["--no-ask-password", action.as_str()])
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "systemctl {} failed ({}): {}",
            action.as_str(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tactus-system-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn fake_device(class_dir: &Path, name: &str, brightness: u32, max: u32) -> PathBuf {
        let dev = class_dir.join(name);
        fs::create_dir_all(&dev).expect("create device dir");
        fs::write(dev.join("brightness"), format!("{brightness}\n")).expect("write brightness");
        fs::write(dev.join("max_brightness"), format!("{max}\n")).expect("write max");
        dev
    }

    #[test]
    fn min_brightness_keeps_screen_visible() {
        assert_eq!(min_brightness(255), 26);
        assert_eq!(min_brightness(100), 10);
        assert_eq!(min_brightness(7), 1);
        assert_eq!(min_brightness(1), 1);
    }

    #[test]
    fn finds_first_usable_backlight_and_reads_it() {
        let class_dir = temp_dir("find");
        assert_eq!(find_backlight(&class_dir.join("missing")), None);
        assert_eq!(find_backlight(&class_dir), None);

        fake_device(&class_dir, "0-broken", 5, 0);
        let dev = fake_device(&class_dir, "10-0045", 200, 255);
        assert_eq!(find_backlight(&class_dir), Some(dev.clone()));
        assert_eq!(
            read_backlight(&dev).expect("read"),
            Backlight {
                brightness: 200,
                max: 255,
                min: 26
            }
        );
        let _ = fs::remove_dir_all(&class_dir);
    }

    #[test]
    fn write_backlight_clamps_to_safe_range() {
        let class_dir = temp_dir("write");
        let dev = fake_device(&class_dir, "panel", 255, 255);

        assert_eq!(write_backlight(&dev, 128).expect("write"), 128);
        assert_eq!(read_backlight(&dev).expect("read").brightness, 128);
        assert_eq!(write_backlight(&dev, 0).expect("write"), 26);
        assert_eq!(write_backlight(&dev, 9999).expect("write"), 255);
        let _ = fs::remove_dir_all(&class_dir);
    }

    #[test]
    fn parses_power_actions() {
        assert_eq!(PowerAction::parse("poweroff"), Some(PowerAction::PowerOff));
        assert_eq!(PowerAction::parse("reboot"), Some(PowerAction::Reboot));
        assert_eq!(PowerAction::parse("halt"), None);
        assert_eq!(PowerAction::Reboot.as_str(), "reboot");
    }
}
