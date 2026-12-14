//! org.freedesktop.ReserveDevice1 client for exclusive ALSA output.
//!
//! PipeWire/WirePlumber (and PulseAudio, JACK) coordinate raw access to a
//! sound card through the session-bus name `org.freedesktop.ReserveDevice1.AudioN`.
//! Opening `hw:N` behind the sound server's back makes its node fail with
//! EBUSY; WirePlumber then destroys the node and never re-creates it, so the
//! card stays dead until it is re-plugged. Holding the reservation instead
//! makes WirePlumber tear the card down cleanly before we open it and rebuild
//! it as soon as we let go.

use std::time::{Duration, Instant};

use zbus::blocking::Connection;
use zbus::fdo::{RequestNameFlags, RequestNameReply};

/// Higher than WirePlumber (-20) and PulseAudio (0), like JACK.
const PRIORITY: i32 = 10;

#[zbus::proxy(interface = "org.freedesktop.ReserveDevice1")]
trait ReserveDevice1 {
    fn request_release(&self, priority: i32) -> zbus::Result<bool>;
}

struct Reservation {
    device_name: String,
}

#[zbus::interface(name = "org.freedesktop.ReserveDevice1")]
impl Reservation {
    /// We don't support yielding the DAC mid-playback.
    fn request_release(&self, _priority: i32) -> bool {
        false
    }

    #[zbus(property)]
    fn priority(&self) -> i32 {
        PRIORITY
    }

    #[zbus(property)]
    fn application_name(&self) -> &str {
        "SONE"
    }

    #[zbus(property)]
    fn application_device_name(&self) -> &str {
        &self.device_name
    }
}

/// Holds `org.freedesktop.ReserveDevice1.AudioN` until dropped.
pub struct DeviceReservation {
    conn: Option<Connection>,
    name: String,
    /// Default sink when we took the card. Desktop mixers (GNOME's) re-point
    /// the default elsewhere once it vanishes, and WirePlumber then keeps that
    /// choice after the card comes back, so we put it back ourselves.
    prev_default_sink: Option<String>,
}

impl DeviceReservation {
    /// Acquire the reservation for the card behind an ALSA device string
    /// (`hw:0,0`, `plughw:CARD=AUDIO,DEV=0`, ...). Returns None when the
    /// device has no card or there is no session bus / reservation service —
    /// callers then fall back to opening the device directly.
    pub fn acquire(device: &str) -> Option<Self> {
        let card = alsa_card_index(device)?;
        let device = device.to_string();
        let prev_default_sink = pactl(&["get-default-sink"]).map(|s| s.trim().to_string());
        // Off-thread: zbus's blocking API must not run inside a tokio runtime.
        std::thread::spawn(move || acquire_blocking(card, &device))
            .join()
            .ok()
            .flatten()
            .map(|(conn, name)| Self { conn: Some(conn), name, prev_default_sink })
    }
}

impl Drop for DeviceReservation {
    fn drop(&mut self) {
        let Some(conn) = self.conn.take() else { return };
        let name = std::mem::take(&mut self.name);
        // Only restore a default that went away with this card.
        let restore = self.prev_default_sink.take().filter(|s| !sink_exists(s));
        let _ = std::thread::spawn(move || {
            if let Err(e) = conn.release_name(name.as_str()) {
                log::warn!("[reserve] failed to release {name}: {e}");
                return;
            }
            log::info!("[reserve] released {name}");
            drop(conn);
            if let Some(sink) = restore {
                // Detached: the sound server takes a moment to rebuild the card.
                std::thread::spawn(move || restore_default_sink(&sink));
            }
        })
        .join();
    }
}

fn acquire_blocking(card: u32, device: &str) -> Option<(Connection, String)> {
    let name = format!("org.freedesktop.ReserveDevice1.Audio{card}");
    let path = format!("/org/freedesktop/ReserveDevice1/Audio{card}");

    let conn = zbus::blocking::connection::Builder::session()
        .and_then(|b| b.serve_at(path.as_str(), Reservation { device_name: device.to_string() }))
        .and_then(|b| b.build())
        .map_err(|e| log::warn!("[reserve] no session bus: {e}"))
        .ok()?;

    let request = |flags| conn.request_name_with_flags(name.as_str(), flags);

    match request(RequestNameFlags::DoNotQueue.into()) {
        Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => {
            log::info!("[reserve] acquired {name} (was free)");
            return Some((conn, name));
        }
        Ok(_) | Err(zbus::Error::NameTaken) => {}
        Err(e) => {
            log::warn!("[reserve] RequestName {name} failed: {e}");
            return None;
        }
    }

    // Someone (normally WirePlumber) holds it: ask them to let go.
    let released = ReserveDevice1ProxyBlocking::builder(&conn)
        .destination(name.as_str())
        .and_then(|b| b.path(path.as_str()))
        .and_then(|b| b.build())
        .and_then(|p| p.request_release(PRIORITY));
    match released {
        Ok(true) => {}
        Ok(false) => {
            log::warn!("[reserve] current owner of {name} refused to release");
            return None;
        }
        Err(e) => {
            log::warn!("[reserve] RequestRelease on {name} failed: {e}");
            return None;
        }
    }

    // The owner releases asynchronously; retry briefly.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match request(RequestNameFlags::ReplaceExisting | RequestNameFlags::DoNotQueue) {
            Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => {
                log::info!("[reserve] acquired {name}");
                return Some((conn, name));
            }
            Ok(_) | Err(zbus::Error::NameTaken) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50))
            }
            Ok(_) | Err(zbus::Error::NameTaken) => {
                log::warn!("[reserve] {name} still taken after RequestRelease");
                return None;
            }
            Err(e) => {
                log::warn!("[reserve] RequestName {name} failed: {e}");
                return None;
            }
        }
    }
}

fn restore_default_sink(sink: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !sink_exists(sink) {
        if Instant::now() >= deadline {
            log::warn!("[reserve] {sink} did not come back; leaving default sink alone");
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let current = pactl(&["get-default-sink"]).map(|s| s.trim().to_string());
    if current.as_deref() != Some(sink) {
        log::info!("[reserve] restoring default sink {sink} (was {current:?})");
        pactl(&["set-default-sink", sink]);
    }
}

fn sink_exists(sink: &str) -> bool {
    pactl(&["list", "short", "sinks"])
        .is_some_and(|out| out.lines().any(|l| l.split('\t').nth(1) == Some(sink)))
}

fn pactl(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("pactl")
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Card index from `<plugin>:N[,...]` or `<plugin>:CARD=Name[,...]`.
fn alsa_card_index(device: &str) -> Option<u32> {
    let body = device.split_once(':')?.1;
    let spec = body.split(',').next()?;
    let spec = spec.strip_prefix("CARD=").unwrap_or(spec);
    if let Ok(n) = spec.parse() {
        return Some(n);
    }
    // /proc/asound/<Name> is a symlink to cardN.
    let target = std::fs::read_link(format!("/proc/asound/{spec}")).ok()?;
    target.to_str()?.strip_prefix("card")?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::alsa_card_index;

    #[test]
    fn card_index_numeric() {
        assert_eq!(alsa_card_index("hw:0,0"), Some(0));
        assert_eq!(alsa_card_index("plughw:3"), Some(3));
        assert_eq!(alsa_card_index("hw:CARD=2,DEV=0"), Some(2));
    }

    #[test]
    fn card_index_none() {
        assert_eq!(alsa_card_index("default"), None);
        assert_eq!(alsa_card_index("hw:CARD=NoSuchCardXyz,DEV=0"), None);
    }
}

