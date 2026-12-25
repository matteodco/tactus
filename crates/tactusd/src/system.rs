//! Local-display system controls: sysfs backlight brightness, logind power actions, and
//! host health readings (CPU load, SoC temperature, Raspberry Pi under-voltage alarm).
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

/// Default kernel CPU statistics file.
pub const PROC_STAT: &str = "/proc/stat";
/// Default SoC temperature sensor (millidegrees Celsius).
pub const THERMAL_TEMP: &str = "/sys/class/thermal/thermal_zone0/temp";
/// Default hardware-monitor class directory (Raspberry Pi `rpi_volt` lives here).
pub const HWMON_CLASS_DIR: &str = "/sys/class/hwmon";

/// Cumulative CPU time counters from the aggregate `cpu` line of `/proc/stat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuTimes {
    pub busy: u64,
    pub total: u64,
}

/// Parse the aggregate `cpu` line of `/proc/stat` (idle = `idle + iowait`; guest time is
/// already counted in `user`/`nice`, so only the first eight fields are summed).
pub fn parse_cpu_times(stat: &str) -> Option<CpuTimes> {
    let line = stat.lines().find(|l| l.starts_with("cpu "))?;
    let fields: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    if fields.len() < 4 {
        return None;
    }
    let total: u64 = fields.iter().sum();
    let idle = fields[3] + fields.get(4).copied().unwrap_or(0);
    Some(CpuTimes {
        busy: total.saturating_sub(idle),
        total,
    })
}

/// Read cumulative CPU times.
pub fn read_cpu_times(path: &Path) -> io::Result<CpuTimes> {
    parse_cpu_times(&fs::read_to_string(path)?)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unparsable /proc/stat"))
}

/// Busy percentage (`0..=100`) between two samples, or `None` if no time has elapsed.
pub fn cpu_percent(prev: CpuTimes, now: CpuTimes) -> Option<f64> {
    let total = now.total.checked_sub(prev.total)?;
    if total == 0 {
        return None;
    }
    let busy = now.busy.saturating_sub(prev.busy).min(total);
    Some(busy as f64 * 100.0 / total as f64)
}

/// Read a thermal sensor in degrees Celsius.
pub fn read_temp_c(path: &Path) -> io::Result<f64> {
    let milli: i64 = fs::read_to_string(path)?
        .trim()
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad temperature"))?;
    Ok(milli as f64 / 1000.0)
}

/// Live Raspberry Pi under-voltage alarm (`rpi_volt` hwmon `in0_lcrit_alarm`), or `None`
/// when the board has no such sensor.
pub fn read_undervoltage(hwmon_class_dir: &Path) -> Option<bool> {
    let entries = fs::read_dir(hwmon_class_dir).ok()?;
    entries.flatten().map(|e| e.path()).find_map(|dev| {
        let name = fs::read_to_string(dev.join("name")).ok()?;
        if name.trim() != "rpi_volt" {
            return None;
        }
        Some(read_u32(&dev.join("in0_lcrit_alarm")).ok()? != 0)
    })
}

/// WiFi interface running the `tactus-ap` hostapd access point.
pub const AP_INTERFACE: &str = "wlan0";
const IW: &str = "/usr/sbin/iw";

/// Live state of the board's WiFi access point.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ApStatus {
    /// The interface is up in AP mode.
    pub active: bool,
    pub ssid: Option<String>,
    pub channel: Option<u32>,
    /// Associated client stations.
    pub clients: usize,
}

/// Parse `iw dev <if> info`; `active` only when the interface is in AP mode.
pub fn parse_iw_info(out: &str) -> ApStatus {
    let mut status = ApStatus::default();
    for line in out.lines().map(str::trim) {
        if let Some(ssid) = line.strip_prefix("ssid ") {
            status.ssid = Some(ssid.to_string());
        } else if line == "type AP" {
            status.active = true;
        } else if let Some(rest) = line.strip_prefix("channel ") {
            status.channel = rest.split_whitespace().next().and_then(|c| c.parse().ok());
        }
    }
    status
}

/// Count stations in `iw dev <if> station dump` output.
pub fn count_stations(out: &str) -> usize {
    out.lines().filter(|l| l.starts_with("Station ")).count()
}

/// Query the access point with `iw` (nl80211 station dumps need no privileges), or `None`
/// when `iw` is unavailable.
pub fn read_ap_status(iface: &str) -> Option<ApStatus> {
    let run = |args: &[&str]| -> Option<String> {
        let out = Command::new(IW).args(args).output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    if !Path::new(IW).exists() {
        return None;
    }
    let mut status = run(&["dev", iface, "info"])
        .map(|o| parse_iw_info(&o))
        .unwrap_or_default();
    if status.active {
        status.clients = run(&["dev", iface, "station", "dump"]).map_or(0, |o| count_stations(&o));
    }
    Some(status)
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
    fn computes_cpu_load_between_samples() {
        let a = parse_cpu_times("cpu  100 50 50 700 100 0 0 0 0 0\ncpu0 1 2 3 4\n").expect("a");
        assert_eq!(
            a,
            CpuTimes {
                busy: 200,
                total: 1000
            }
        );
        let b = parse_cpu_times("cpu  200 50 100 800 150 0 0 0 0 0\n").expect("b");
        // +150 busy of +300 total.
        assert_eq!(cpu_percent(a, b), Some(50.0));
        assert_eq!(cpu_percent(b, b), None);
        assert_eq!(cpu_percent(b, a), None, "counter reset");
        assert!(parse_cpu_times("intr 1 2 3\n").is_none());
    }

    #[test]
    fn reads_temperature_and_undervoltage_alarm() {
        let dir = temp_dir("sensors");
        let temp = dir.join("temp");
        fs::write(&temp, "58534\n").expect("write temp");
        assert!((read_temp_c(&temp).expect("temp") - 58.534).abs() < 1e-9);

        let hwmon = dir.join("hwmon");
        for (dev, name) in [("hwmon0", "cpu_thermal"), ("hwmon1", "rpi_volt")] {
            fs::create_dir_all(hwmon.join(dev)).expect("mkdir");
            fs::write(hwmon.join(dev).join("name"), format!("{name}\n")).expect("name");
        }
        assert_eq!(read_undervoltage(&hwmon), None, "alarm file missing");
        fs::write(hwmon.join("hwmon1/in0_lcrit_alarm"), "1\n").expect("alarm");
        assert_eq!(read_undervoltage(&hwmon), Some(true));
        fs::write(hwmon.join("hwmon1/in0_lcrit_alarm"), "0\n").expect("alarm");
        assert_eq!(read_undervoltage(&hwmon), Some(false));
        assert_eq!(read_undervoltage(&dir.join("missing")), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_access_point_state() {
        let info = "Interface wlan0\n\tifindex 3\n\taddr b8:27:eb:23:0b:fd\n\tssid Tactus\n\ttype AP\n\twiphy 0\n\tchannel 36 (5180 MHz), width: 20 MHz, center1: 5180 MHz\n";
        assert_eq!(
            parse_iw_info(info),
            ApStatus {
                active: true,
                ssid: Some("Tactus".to_string()),
                channel: Some(36),
                clients: 0,
            }
        );
        assert!(!parse_iw_info("Interface wlan0\n\ttype managed\n").active);
        let dump = "Station aa:bb:cc:00:00:01 (on wlan0)\n\tinactive time:\t10 ms\nStation aa:bb:cc:00:00:02 (on wlan0)\n\tauthorized:\tyes\n";
        assert_eq!(count_stations(dump), 2);
        assert_eq!(count_stations(""), 0);
    }

    #[test]
    fn parses_power_actions() {
        assert_eq!(PowerAction::parse("poweroff"), Some(PowerAction::PowerOff));
        assert_eq!(PowerAction::parse("reboot"), Some(PowerAction::Reboot));
        assert_eq!(PowerAction::parse("halt"), None);
        assert_eq!(PowerAction::Reboot.as_str(), "reboot");
    }
}
