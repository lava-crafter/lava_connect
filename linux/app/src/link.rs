// SPDX-License-Identifier: GPL-3.0-or-later
//! Wi-Fi Direct links on Linux: join the group a tablet created, through NetworkManager, as an
//! ordinary Wi-Fi client (docs/wifi-direct.md, route A). Needs no root: NetworkManager's polkit
//! rules let the desktop user activate connections.
use crate::display::CoreSender;
use anyhow::{Context, Result, bail, ensure};
use lava_core::{Command, CoreEvent, LinkRole, LinkSupport};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use zbus::{
    blocking::{Connection, Proxy},
    zvariant::{OwnedObjectPath, Value},
};

const NM: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const ACCESS_POINT: &str = "org.freedesktop.NetworkManager.AccessPoint";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
/// `NM_DEVICE_TYPE_WIFI`.
const TYPE_WIFI: u32 = 2;
/// `NM_DEVICE_STATE_UNAVAILABLE` (e.g. Wi-Fi switched off) and `..._ACTIVATED`.
const STATE_UNAVAILABLE: u32 = 20;
const STATE_ACTIVATED: u32 = 100;
/// `NM_ACTIVE_CONNECTION_STATE_ACTIVATED` / `..._DEACTIVATED`.
const ACTIVE_ACTIVATED: u32 = 2;
const ACTIVE_DEACTIVATED: u32 = 4;
/// Name of the temporary connection, also how an earlier one of ours is recognised.
const CONNECTION_ID: &str = "Lava Connect Wi-Fi Direct";
/// How long to look for the group's network and to wait for the connection to come up; the
/// core gives the whole setup 30 seconds.
const SCAN_TIMEOUT: Duration = Duration::from_secs(12);
const ACTIVATE_TIMEOUT: Duration = Duration::from_secs(15);

/// What this computer can do: join a group when NetworkManager manages a Wi-Fi device.
pub fn support() -> LinkSupport {
    let join = (|| -> Result<bool> {
        let bus = Connection::system()?;
        Ok(!wifi_devices(&bus)?.is_empty())
    })()
    .unwrap_or_else(|error| {
        tracing::info!(%error, "Wi-Fi Direct unavailable: no NetworkManager Wi-Fi device");
        false
    });
    LinkSupport { host: false, join }
}

struct Link {
    stop: Arc<AtomicBool>,
    thread: thread::JoinHandle<()>,
}

/// Runs one thread per link the core asks for.
pub struct LinkManager {
    core: CoreSender,
    links: HashMap<String, Link>,
}

impl LinkManager {
    pub fn new(core: CoreSender) -> Self {
        Self {
            core,
            links: HashMap::new(),
        }
    }

    pub fn handle(&mut self, event: &CoreEvent) {
        match event {
            CoreEvent::LinkRequested {
                link_id,
                role,
                ssid,
                passphrase,
                frequency_mhz,
                ..
            } => {
                if *role != LinkRole::Join {
                    (self.core)(Command::LinkFailed {
                        link_id: link_id.clone(),
                        reason: "this computer cannot create a Wi-Fi Direct group".into(),
                    });
                    return;
                }
                self.reap();
                let stop = Arc::new(AtomicBool::new(false));
                let request = Request {
                    link_id: link_id.clone(),
                    ssid: ssid.clone(),
                    passphrase: passphrase.clone(),
                    frequency_mhz: *frequency_mhz,
                };
                let core = self.core.clone();
                let flag = stop.clone();
                let spawned = thread::Builder::new()
                    .name("lava-link".into())
                    .spawn(move || run(core, request, flag));
                match spawned {
                    Ok(thread) => {
                        self.links.insert(link_id.clone(), Link { stop, thread });
                    }
                    Err(error) => (self.core)(Command::LinkFailed {
                        link_id: link_id.clone(),
                        reason: error.to_string(),
                    }),
                }
            }
            CoreEvent::LinkReleased { link_id, .. } => {
                if let Some(link) = self.links.remove(link_id) {
                    // The thread leaves the network; it does not need to be waited for.
                    link.stop.store(true, Ordering::Relaxed);
                }
            }
            _ => {}
        }
    }

    /// Leaves every network, e.g. when the app quits.
    pub fn stop_all(&mut self) {
        for (_, link) in self.links.drain() {
            link.stop.store(true, Ordering::Relaxed);
            let _ = link.thread.join();
        }
    }

    fn reap(&mut self) {
        self.links.retain(|_, link| !link.thread.is_finished());
    }
}

impl Drop for LinkManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

struct Request {
    link_id: String,
    ssid: String,
    passphrase: String,
    frequency_mhz: u32,
}

fn run(core: CoreSender, request: Request, stop: Arc<AtomicBool>) {
    let link_id = request.link_id.clone();
    let failed = |reason: String| {
        core(Command::LinkFailed {
            link_id: link_id.clone(),
            reason,
        })
    };
    let bus = match Connection::system() {
        Ok(bus) => bus,
        Err(error) => return failed(format!("no system D-Bus: {error}")),
    };
    let active = match join(&bus, &request, &stop) {
        Ok(Some(active)) => active,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "Wi-Fi Direct join failed");
            return failed(format!("{error:#}"));
        }
    };
    tracing::info!("joined the Wi-Fi Direct group");
    core(Command::LinkJoined {
        link_id: link_id.clone(),
    });
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(500));
        if active_state(&bus, &active) != Some(ACTIVE_ACTIVATED) {
            if !stop.load(Ordering::Relaxed) {
                failed("left the Wi-Fi Direct network".into());
            }
            break;
        }
    }
    deactivate(&bus, &active);
}

/// Joins the group's network. `None`: stopped before it was up (already left).
fn join(bus: &Connection, request: &Request, stop: &AtomicBool) -> Result<Option<OwnedObjectPath>> {
    let device = wifi_devices(bus)?
        .into_iter()
        .next()
        .context("no Wi-Fi device")?;
    let state: u32 = proxy(bus, device.as_str(), DEVICE)?.get_property("State")?;
    ensure!(state > STATE_UNAVAILABLE, "Wi-Fi is turned off");
    if state == STATE_ACTIVATED && !ours(bus, &device)? {
        bail!(
            "the Wi-Fi card is connected to another network, which Wi-Fi Direct would disconnect"
        );
    }
    let ssid = request.ssid.as_bytes();
    let access_point = find_network(bus, &device, ssid, request.frequency_mhz, stop)?;
    let Some(access_point) = access_point else {
        return Ok(None);
    };
    let settings = connection_settings(ssid, &request.passphrase);
    let options = HashMap::from([("persist", Value::from("volatile"))]);
    let nm = proxy(bus, NM_PATH, NM)?;
    let (_, active, _): (
        OwnedObjectPath,
        OwnedObjectPath,
        HashMap<String, zbus::zvariant::OwnedValue>,
    ) = nm
        .call(
            "AddAndActivateConnection2",
            &(settings, &device, &access_point, options),
        )
        .context("NetworkManager refused the connection")?;
    let start = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) {
            deactivate(bus, &active);
            return Ok(None);
        }
        match active_state(bus, &active) {
            Some(ACTIVE_ACTIVATED) => return Ok(Some(active)),
            None | Some(ACTIVE_DEACTIVATED) => {
                bail!(
                    "could not connect to the Wi-Fi Direct network (wrong password or out of range)"
                )
            }
            _ if start.elapsed() > ACTIVATE_TIMEOUT => {
                deactivate(bus, &active);
                bail!("connecting to the Wi-Fi Direct network timed out");
            }
            _ => thread::sleep(Duration::from_millis(200)),
        }
    }
}

/// Scans until the group's network shows up; returns its access point object.
fn find_network(
    bus: &Connection,
    device: &OwnedObjectPath,
    ssid: &[u8],
    frequency_mhz: u32,
    stop: &AtomicBool,
) -> Result<Option<OwnedObjectPath>> {
    let wireless = proxy(bus, device.as_str(), WIRELESS)?;
    let start = Instant::now();
    let mut scanned: Option<Instant> = None;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        // A directed scan finds a group that has just come up; NetworkManager refuses scans
        // that come too quickly, which is harmless.
        if scanned.is_none_or(|at| at.elapsed() > Duration::from_secs(3)) {
            let options = HashMap::from([("ssids", Value::from(vec![ssid.to_vec()]))]);
            if let Err(error) = wireless.call::<_, _, ()>("RequestScan", &(options,)) {
                tracing::debug!(%error, "scan request refused");
            }
            scanned = Some(Instant::now());
        }
        let paths: Vec<OwnedObjectPath> = wireless.call("GetAllAccessPoints", &())?;
        let mut seen = Vec::new();
        for path in paths {
            let Ok(ap) = proxy(bus, path.as_str(), ACCESS_POINT) else {
                continue;
            };
            let (Ok(name), Ok(frequency), Ok(strength)) = (
                ap.get_property::<Vec<u8>>("Ssid"),
                ap.get_property::<u32>("Frequency"),
                ap.get_property::<u8>("Strength"),
            ) else {
                continue;
            };
            seen.push((path, name, frequency, strength));
        }
        if let Some(path) = pick_network(seen, ssid, frequency_mhz) {
            return Ok(Some(path));
        }
        if start.elapsed() > SCAN_TIMEOUT {
            bail!("the Wi-Fi Direct network did not appear; is the other device nearby?");
        }
        thread::sleep(Duration::from_millis(500));
    }
}

/// The access point with this name: on the announced frequency if there is one, else the
/// strongest.
fn pick_network<P>(seen: Vec<(P, Vec<u8>, u32, u8)>, ssid: &[u8], frequency_mhz: u32) -> Option<P> {
    seen.into_iter()
        .filter(|(_, name, _, _)| name == ssid)
        .max_by_key(|(_, _, frequency, strength)| {
            (frequency_mhz != 0 && *frequency == frequency_mhz, *strength)
        })
        .map(|(path, ..)| path)
}

/// A temporary WPA2 client connection that never becomes the default route or DNS: the group
/// only carries traffic to the tablet.
fn connection_settings<'a>(
    ssid: &[u8],
    passphrase: &'a str,
) -> HashMap<&'static str, HashMap<&'static str, Value<'a>>> {
    HashMap::from([
        (
            "connection",
            HashMap::from([
                ("id", Value::from(CONNECTION_ID)),
                ("type", Value::from("802-11-wireless")),
                ("autoconnect", Value::from(false)),
            ]),
        ),
        (
            "802-11-wireless",
            HashMap::from([
                ("ssid", Value::from(ssid.to_vec())),
                ("mode", Value::from("infrastructure")),
                // NM_SETTING_WIRELESS_POWERSAVE_DISABLE: power saving adds latency.
                ("powersave", Value::from(2u32)),
            ]),
        ),
        (
            "802-11-wireless-security",
            HashMap::from([
                ("key-mgmt", Value::from("wpa-psk")),
                ("psk", Value::from(passphrase)),
            ]),
        ),
        (
            "ipv4",
            HashMap::from([
                ("method", Value::from("auto")),
                ("never-default", Value::from(true)),
                ("ignore-auto-dns", Value::from(true)),
                // The core dials the group owner's IPv4 address.
                ("may-fail", Value::from(false)),
            ]),
        ),
        (
            "ipv6",
            HashMap::from([("method", Value::from("link-local"))]),
        ),
    ])
}

fn proxy(bus: &Connection, path: &str, interface: &'static str) -> Result<Proxy<'static>> {
    // No property cache: states are polled and must be current.
    Ok(zbus::blocking::proxy::Builder::<Proxy>::new(bus)
        .destination(NM)?
        .path(path.to_owned())?
        .interface(interface)?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()?)
}

fn wifi_devices(bus: &Connection) -> Result<Vec<OwnedObjectPath>> {
    let nm = proxy(bus, NM_PATH, NM)?;
    let devices: Vec<OwnedObjectPath> = nm.call("GetDevices", &())?;
    Ok(devices
        .into_iter()
        .filter(|path| {
            proxy(bus, path.as_str(), DEVICE)
                .and_then(|device| Ok(device.get_property::<u32>("DeviceType")?))
                .is_ok_and(|kind| kind == TYPE_WIFI)
        })
        .collect())
}

/// Whether the device's current connection is an earlier one of ours (safe to replace).
fn ours(bus: &Connection, device: &OwnedObjectPath) -> Result<bool> {
    let active: OwnedObjectPath =
        proxy(bus, device.as_str(), DEVICE)?.get_property("ActiveConnection")?;
    if active.as_str() == "/" {
        return Ok(false);
    }
    let id: String = proxy(bus, active.as_str(), ACTIVE)?.get_property("Id")?;
    Ok(id == CONNECTION_ID)
}

fn active_state(bus: &Connection, active: &OwnedObjectPath) -> Option<u32> {
    proxy(bus, active.as_str(), ACTIVE)
        .ok()?
        .get_property("State")
        .ok()
}

/// Leaves the network; the volatile connection is then deleted by NetworkManager.
fn deactivate(bus: &Connection, active: &OwnedObjectPath) {
    let result = proxy(bus, NM_PATH, NM)
        .and_then(|nm| Ok(nm.call::<_, _, ()>("DeactivateConnection", &(active,))?));
    if let Err(error) = result {
        tracing::debug!(%error, "Wi-Fi Direct connection already gone");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads (never changes) the real NetworkManager: `cargo test -- --ignored`.
    #[test]
    #[ignore = "needs NetworkManager with a Wi-Fi device"]
    fn network_manager_reports_a_wifi_device_and_its_networks() {
        assert!(support().join);
        let bus = Connection::system().unwrap();
        let device = wifi_devices(&bus).unwrap().remove(0);
        let wireless = proxy(&bus, device.as_str(), WIRELESS).unwrap();
        let networks: Vec<OwnedObjectPath> = wireless.call("GetAllAccessPoints", &()).unwrap();
        for path in networks {
            let ap = proxy(&bus, path.as_str(), ACCESS_POINT).unwrap();
            ap.get_property::<Vec<u8>>("Ssid").unwrap();
            ap.get_property::<u32>("Frequency").unwrap();
            ap.get_property::<u8>("Strength").unwrap();
        }
    }

    #[test]
    fn the_network_on_the_announced_frequency_wins_then_the_strongest() {
        let seen = || {
            vec![
                ("a", b"DIRECT-ab-x".to_vec(), 2437, 90),
                ("b", b"DIRECT-ab-x".to_vec(), 5180, 40),
                ("c", b"Home".to_vec(), 5180, 100),
                ("d", b"DIRECT-ab-x".to_vec(), 5745, 60),
            ]
        };
        assert_eq!(pick_network(seen(), b"DIRECT-ab-x", 5180), Some("b"));
        assert_eq!(pick_network(seen(), b"DIRECT-ab-x", 0), Some("a"));
        assert_eq!(pick_network(seen(), b"DIRECT-ab-x", 2412), Some("a"));
        assert_eq!(pick_network(seen(), b"DIRECT-zz", 0), None);
    }

    #[test]
    fn the_connection_never_takes_the_default_route_or_dns() {
        let settings = connection_settings(b"DIRECT-ab-x", "secret12");
        assert_eq!(settings["connection"]["autoconnect"], Value::from(false));
        assert_eq!(settings["ipv4"]["never-default"], Value::from(true));
        assert_eq!(settings["ipv4"]["ignore-auto-dns"], Value::from(true));
        assert_eq!(settings["ipv6"]["method"], Value::from("link-local"));
        assert_eq!(
            settings["802-11-wireless"]["ssid"],
            Value::from(b"DIRECT-ab-x".to_vec())
        );
        assert_eq!(
            settings["802-11-wireless-security"]["psk"],
            Value::from("secret12")
        );
    }
}
