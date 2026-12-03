use anyhow::Result;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::{
    config::{ConnectionMode, ConnectionTargetConfig, TargetPeer, TcpKeepaliveConfig},
    streamer::{StreamerMsg, tcp_streamer},
};

use super::{
    AudioStream, ConnectError, StreamerTrait, TransportPath,
    adb_streamer::{
        self, DeviceKind, ensure_reverse_proxy, probe_devices,
        remove_other_lane_tunnels, remove_port_tunnels, remove_adb_reverse_proxy,
        reverse_mapping_present, start_adb_server, wake_android_app,
    },
    tcp_streamer::{MAX_SESSIONS, ReversePortMap, TcpStreamer},
};

/// How often the watcher re-reads `adb devices`. Kept at the same cadence as
/// the ADB watcher so both transports react to a plug within one tick.
const DEVICE_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Floor between two silent wakes of the same serial. A tunnel that keeps
/// vanishing (an adb server in a restart loop, a flapping cable) would
/// otherwise ask the phone to connect on every tick.
const WAKE_BACKOFF: [Duration; 4] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(120),
    Duration::from_secs(600),
];
/// A serial quiet for this long starts over at the shortest interval. Strictly
/// larger than the top rung of [`WAKE_BACKOFF`], so the last rung is reachable
/// on its own instead of collapsing into the reset.
const WAKE_QUIET_RESET: Duration = Duration::from_secs(900);

/// Per-serial wake throttle, shared by every watcher in the process.
///
/// The watcher is restarted on every Connect (`AutoStreamer::new`), so a
/// per-loop `Instant` would forget the last wake and a flapping cable could
/// relaunch the app on each reconnect. Backing off per serial instead of per
/// streamer keeps one bad device from consuming the whole budget.
#[derive(Debug, Default)]
struct WakeEntry {
    last: Option<Instant>,
    streak: u32,
}

#[derive(Debug, Default)]
struct WakeGate {
    entries: HashMap<String, WakeEntry>,
}

impl WakeGate {
    fn allow(&mut self, serial: &str, now: Instant) -> bool {
        if !self.entries.contains_key(serial) {
            // forget serials that have been quiet long enough to have reset
            // anyway; the map is tiny (one entry per device) but it should not
            // grow with every serial a machine has ever seen
            self.entries.retain(|_, entry| match entry.last {
                None => true,
                Some(last) => now.saturating_duration_since(last) < WAKE_QUIET_RESET,
            });
            self.entries
                .insert(serial.to_string(), WakeEntry::default());
        }
        let entry = self
            .entries
            .get_mut(serial)
            .expect("just inserted the entry");

        if entry
            .last
            .is_some_and(|last| now.saturating_duration_since(last) >= WAKE_QUIET_RESET)
        {
            entry.streak = 0;
        }

        // streak counts the wakes already sent: 0 is the first one, 1 means
        // the next one has to wait `WAKE_BACKOFF[0]`, and so on.
        let delay = if entry.streak == 0 {
            Duration::ZERO
        } else {
            WAKE_BACKOFF[(entry.streak as usize - 1).min(WAKE_BACKOFF.len() - 1)]
        };
        if entry
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < delay)
        {
            return false;
        }

        entry.last = Some(now);
        entry.streak = entry.streak.saturating_add(1);
        true
    }
}

static WAKE_GATE: OnceLock<Mutex<WakeGate>> = OnceLock::new();

fn wake_gate() -> &'static Mutex<WakeGate> {
    WAKE_GATE.get_or_init(|| Mutex::new(WakeGate::default()))
}

/// Automatic transport: one wildcard listener that serves both paths.
///
/// `adb reverse tcp:<port> tcp:<port>` forwards to the PC's loopback and a
/// wildcard socket accepts loopback and LAN connections identically, so the
/// cable can come and go without swapping streamers, rebinding the port or
/// rebuilding the audio path. The watcher only owns the tunnel.
pub struct AutoStreamer {
    tcp_streamer: TcpStreamer,
    /// owns the `adb reverse` mapping for the lifetime of the streamer
    device_watch: JoinHandle<()>,
    /// LAN address the phone is told to use once the cable is out
    fallback_ip: Option<IpAddr>,
    /// raised by the watcher when a cable appeared or its tunnel came back
    usb_kick: Arc<Notify>,
    /// `serial -> loopback 端口` 的稳定分配，与 TcpStreamer 共享。
    ports: Arc<Mutex<ReversePortMap>>,
}

/// Wake the phone app, backing off per serial across the whole process.
///
/// Shared by every wake path — the Auto watcher, the ADB watcher and the
/// explicit-ADB startup — so a flapping cable cannot wake the phone on every
/// replug just because the mode is not `Auto`.
/// Returns whether a wake intent was actually sent. Callers use this to avoid
/// kicking a LAN stream when the phone has not learned its new port yet.
pub(crate) async fn wake_if_due(
    serial: &str,
    fallback_ip: Option<IpAddr>,
    port: u16,
    note: &mut Option<String>,
) -> bool {
    let allowed = {
        let mut gate = wake_gate().lock().expect("wake gate poisoned");
        gate.allow(serial, Instant::now())
    };
    if !allowed {
        debug!("wake for {serial} deferred by the per-device backoff");
        return false;
    }

    match wake_android_app(serial, fallback_ip, port).await {
        Ok(()) => true,
        Err(e) => {
            note_once(note, format!("can't wake AndroidMic on {serial}: {e}"));
            false
        }
    }
}

/// Log `note` only when it differs from the previous one, so a cable that stays
/// plugged in without authorization produces one line instead of one per tick.
pub(crate) fn note_once(last: &mut Option<String>, note: String) {
    if last.as_deref() != Some(note.as_str()) {
        warn!("{note}");
        *last = Some(note);
    }
}

/// Poll the wired device set and keep one reverse tunnel per device.
/// Attach and detach are edges; a tunnel that vanished under a still-attached
/// device (`adb kill-server`, server restart, tunnel GC) is repaired on the
/// next tick because the mapping is verified, not just the device list.
fn spawn_device_watch(
    ports: Arc<Mutex<ReversePortMap>>,
    fallback_ip: Option<IpAddr>,
    usb_kick: Arc<Notify>,
    target: ConnectionTargetConfig,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        // 当前已建好 tunnel 的 (serial, port)。
        let mut tunneled: Vec<(String, u16)> = Vec::new();
        // 目标设备 tunnel 已就绪、但 wake 被 backoff 跳过：后续 tick 重试，
        // wake 真正发出后才 kick。
        let mut kick_pending: Vec<String> = Vec::new();
        // 已经清理过旧 tunnel 的非目标设备，避免每 2s 重复执行 adb reverse。
        let mut cleaned: Vec<String> = Vec::new();
        // tracker per failure category: clearing one must not silence another
        let mut adb_note: Option<String> = None;
        let mut tunnel_note: Option<String> = None;
        let mut wake_note: Option<String> = None;
        let mut multi_note: Option<String> = None;
        let mut unauthorized_note: Option<String> = None;

        // Cold start: the first `adb devices` would otherwise have to launch the
        // server itself and can block on the pipes the daemon inherits.
        start_adb_server().await;

        loop {
            let devices = match probe_devices().await {
                Ok(devices) => {
                    adb_note = None;
                    devices
                }
                Err(e) => {
                    // No `adb` binary or a dead server: stay in the listening
                    // state (AC7) and retry at the poll cadence. The tunnel set
                    // deliberately survives this: forgetting it would turn the
                    // next successful poll into a fake attach edge, and every
                    // adb restart would wake the phone again.
                    note_once(&mut adb_note, format!("adb unavailable: {e}"));
                    tokio::time::sleep(DEVICE_POLL_INTERVAL).await;
                    continue;
                }
            };

            let wired: Vec<String> = devices
                .iter()
                .filter(|device| device.kind == DeviceKind::Wired)
                .map(|device| device.serial.clone())
                .collect();
            let unauthorized: Vec<&str> = devices
                .iter()
                .filter(|device| device.kind == DeviceKind::Unauthorized)
                .map(|device| device.serial.as_str())
                .collect();

            // 多连接：所有有线设备各占一个 lane 端口；只锁 LAN 时一台都不建。
            // 目标设备排在最前，保证它在“Wi-Fi 串流中插入 USB”时拿到 base
            // 端口（手机 Auto 重连时打的默认端口），可以迁回 tunnel。
            let mut desired = target.wired_tunnel_candidates(&wired).unwrap_or_default();
            desired.sort_by_key(|serial| {
                if target.is_empty() {
                    return 0;
                }
                target
                    .match_peer(TargetPeer {
                        serial: Some(serial),
                        ..Default::default()
                    })
                    .rank
                    .unwrap_or(usize::MAX)
            });

            let assignments = {
                let Ok(mut map) = ports.lock() else {
                    tokio::time::sleep(DEVICE_POLL_INTERVAL).await;
                    continue;
                };
                map.assign(&desired)
            };
            let lane_ports = ports.lock().map(|map| map.lane_ports()).unwrap_or_default();

            // 端口变化 / 设备移除：按旧端口精确删除，避免手机拨到别人的 lane。
            let stale: Vec<(String, u16)> = tunneled
                .iter()
                .filter(|(serial, port)| {
                    !assignments
                        .iter()
                        .any(|(assigned, assigned_port)| assigned == serial && assigned_port == port)
                })
                .cloned()
                .collect();
            for (serial, port) in stale {
                info!("wired device no longer targeted: {serial}; removing tunnel on {port}");
                if let Err(e) = remove_adb_reverse_proxy(&serial, port).await {
                    warn!("cannot remove adb proxy for {serial}:{port}: {e}");
                }
                kick_pending.retain(|pending| pending != &serial);
            }

            // 进程被强杀时 Drop 不会执行，上一次运行留下的 reverse 可能还在。
            // 目标为 LAN / 空闲的设备必须清掉旧 tunnel，否则手机 Auto 模式会
            // 优先拨 loopback，连到不属于自己的 lane。
            for serial in wired.iter().filter(|serial| !desired.contains(serial)) {
                if cleaned.contains(serial) {
                    continue;
                }
                remove_port_tunnels(serial, &lane_ports).await;
                cleaned.push(serial.clone());
            }
            cleaned.retain(|serial| wired.contains(serial) && !desired.contains(serial));

            let mut established: Vec<(String, u16)> = Vec::new();
            for (serial, port) in &assignments {
                let is_target = target.is_empty()
                    || target
                        .match_peer(TargetPeer {
                            serial: Some(serial),
                            ..Default::default()
                        })
                        .is_target;
                let already = tunneled
                    .iter()
                    .any(|(known, known_port)| known == serial && known_port == port);
                if !already {
                    info!("wired device selected: {serial} on port {port} (target={is_target})");
                    match ensure_reverse_proxy(serial, *port).await {
                        Ok(()) => {
                            remove_other_lane_tunnels(serial, *port, &lane_ports).await;
                            established.push((serial.clone(), *port));
                            // The phone cannot see the cable, so a stream
                            // already running over Wi-Fi has to be told by
                            // the only side that noticed the attach. Wake
                            // first so the phone learns its own port before
                            // the socket is closed; only kick when the wake
                            // actually went out, otherwise the phone would
                            // re-dial a stale port and land on another lane.
                            let woke =
                                wake_if_due(serial, fallback_ip, *port, &mut wake_note).await;
                            // Only a real target may preempt the current
                            // stream; fallback devices must not.
                            if is_target {
                                if woke {
                                    usb_kick.notify_one();
                                } else if !kick_pending.contains(serial) {
                                    // Wake was throttled: retry next tick and
                                    // kick only once the port reached the phone.
                                    kick_pending.push(serial.clone());
                                }
                            }
                        }
                        Err(e) => note_once(
                            &mut tunnel_note,
                            format!("can't create adb reverse proxy for {serial}: {e}"),
                        ),
                    }
                } else {
                    match reverse_mapping_present(serial, *port).await {
                        Ok(true) => established.push((serial.clone(), *port)),
                        Ok(false) => {
                            info!("adb reverse tunnel missing for {serial}:{port}; rebuilding");
                            match ensure_reverse_proxy(serial, *port).await {
                                Ok(()) => {
                                    established.push((serial.clone(), *port));
                                    // The tunnel coming back does not mean the
                                    // phone is still streaming: an adb server
                                    // restart took the app down with it. Wake
                                    // before the kick for the same reason as
                                    // the attach path above.
                                    let woke =
                                        wake_if_due(serial, fallback_ip, *port, &mut wake_note)
                                            .await;
                                    if is_target {
                                        if woke {
                                            usb_kick.notify_one();
                                        } else if !kick_pending.contains(serial) {
                                            kick_pending.push(serial.clone());
                                        }
                                    }
                                }
                                Err(e) => note_once(
                                    &mut tunnel_note,
                                    format!("can't rebuild adb reverse tunnel: {e}"),
                                ),
                            }
                        }
                        Err(e) => note_once(
                            &mut tunnel_note,
                            format!("can't read the adb reverse tunnel of {serial}: {e}"),
                        ),
                    }
                }
            }

            if wired.len() > 1 {
                let note = if target.is_empty() {
                    format!(
                        "{} wired devices attached; keeping {} standby session(s)",
                        wired.len(),
                        assignments.len().saturating_sub(1)
                    )
                } else {
                    format!(
                        "{} wired devices attached; target lock selects {:?}",
                        wired.len(),
                        desired
                            .iter()
                            .filter(|serial| target.match_peer(TargetPeer {
                                serial: Some(serial),
                                ..Default::default()
                            })
                            .is_target)
                            .collect::<Vec<_>>()
                    )
                };
                note_once(&mut multi_note, note);
            } else {
                multi_note = None;
            }

            if unauthorized.is_empty() {
                unauthorized_note = None;
            } else {
                let note = if target.is_empty() {
                    format!(
                        "cable attached but debugging not authorized ({}); \
                         falling back to Wi-Fi",
                        unauthorized.join(", ")
                    )
                } else {
                    format!(
                        "cable attached but debugging not authorized ({}); \
                         target lock is waiting for {:?}",
                        unauthorized.join(", "),
                        target.preferred
                    )
                };
                note_once(&mut unauthorized_note, note);
            }

            // wake 被 backoff 跳过的目标设备：等 backoff 到期后重试，成功再
            // kick，避免手机先拨旧端口落到别的 lane。
            let mut woken = Vec::new();
            for (serial, port) in &assignments {
                if !kick_pending.contains(serial) {
                    continue;
                }
                let is_target = target
                    .match_peer(TargetPeer {
                        serial: Some(serial),
                        ..Default::default()
                    })
                    .is_target;
                if !is_target {
                    continue;
                }
                if wake_if_due(serial, fallback_ip, *port, &mut wake_note).await {
                    usb_kick.notify_one();
                    woken.push(serial.clone());
                }
            }
            kick_pending.retain(|serial| {
                !woken.contains(serial)
                    && assignments
                        .iter()
                        .any(|(assigned, _)| assigned == serial)
            });

            if established.is_empty() && !tunneled.is_empty() && assignments.is_empty() {
                info!("USB link lost; waiting for the phone over Wi-Fi");
            }
            tunneled = established;

            tokio::time::sleep(DEVICE_POLL_INTERVAL).await;
        }
    })
}

pub async fn new(
    port: u16,
    stream_config: AudioStream,
    keepalive: TcpKeepaliveConfig,
    on_demand_enabled: bool,
    fallback_ip: Option<IpAddr>,
    target: ConnectionTargetConfig,
) -> Result<AutoStreamer, ConnectError> {
    // Wildcard bind: serves the LAN like `Tcp` did, and loopback for the
    // `adb reverse` tunnel, on the same socket.
    let ports = Arc::new(Mutex::new(ReversePortMap::new(
        port,
        MAX_SESSIONS as u16,
    )));
    let tcp_streamer = tcp_streamer::new(
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        port,
        stream_config,
        keepalive,
        on_demand_enabled,
        target.clone(),
        MAX_SESSIONS as u16,
        ports.clone(),
    )
    .await?;
    let port = tcp_streamer.port;

    match fallback_ip {
        Some(ip) => info!("auto transport on port {port}, Wi-Fi fallback address {ip}"),
        None => warn!(
            "auto transport on port {port} without a LAN address: \
             the phone can only reach this PC over USB"
        ),
    }

    let usb_kick = Arc::new(Notify::new());
    let device_watch = spawn_device_watch(ports.clone(), fallback_ip, usb_kick.clone(), target.clone());

    Ok(AutoStreamer {
        tcp_streamer,
        device_watch,
        fallback_ip,
        usb_kick,
        ports,
    })
}

impl AutoStreamer {
    fn path(&self) -> Option<TransportPath> {
        self.tcp_streamer.peer_addr().map(|peer| {
            if peer.ip().is_loopback() {
                TransportPath::Wired
            } else {
                TransportPath::Lan(peer.ip())
            }
        })
    }
}

impl StreamerTrait for AutoStreamer {
    async fn next(&mut self) -> Result<Option<StreamerMsg>, ConnectError> {
        let was_streaming = self.tcp_streamer.is_streaming();

        // A cable that appears mid-stream cannot be picked up by the phone: it
        // holds a live socket to the LAN address and, with no way to observe
        // the cable, keeps using it. Asking the app through an `am start`
        // intent is not a fix — the restart depends on activity lifecycle and
        // a background activity launch is refused outright. The PC owns both
        // ends of the decision, so it closes the socket instead: the phone
        // takes the drop as a lost link, and its `Auto` reconnect walk tries
        // loopback before the LAN address, i.e. the tunnel built on attach.
        // Own handle, so the select holds no borrow of `self` while the other
        // arm borrows the streamer mutably.
        let kick = self.usb_kick.clone();
        let msg = tokio::select! {
            // The kick wins over a frame that arrived at the same time: the
            // audio path is about to be replaced anyway.
            biased;
            _ = kick.notified() => {
                if !self.tcp_streamer.streaming_over_lan() {
                    // Listening, or already on the tunnel: nothing to move.
                    return Ok(None);
                }

                info!(
                    "wired path is available; closing the LAN connection so the phone \
                     re-dials the tunnel"
                );
                self.tcp_streamer.drop_connection().await?
            }
            msg = self.tcp_streamer.next() => msg?,
        };

        if was_streaming && matches!(msg, Some(StreamerMsg::Listening { .. })) {
            info!(
                "connection dropped; the wildcard listener is back up, dial in over USB or Wi-Fi"
            );
        }

        let path = self.path();
        Ok(msg.map(|msg| match msg {
            StreamerMsg::Connected {
                ip, port, client, ..
            } => StreamerMsg::Connected {
                ip,
                port,
                mode: ConnectionMode::Auto,
                path,
                client,
            },
            // The bind is wildcard, so the raw address is `0.0.0.0`; the
            // address worth logging is the one the phone dials next.
            StreamerMsg::Listening { port, .. } => StreamerMsg::Listening {
                ip: self.fallback_ip,
                port,
            },
            other => other,
        }))
    }

    fn reconfigure_stream(&mut self, config: AudioStream) {
        self.tcp_streamer.reconfigure_stream(config)
    }

    fn set_window_visible(&mut self, visible: bool) {
        self.tcp_streamer.set_window_visible(visible)
    }

    fn set_capture_demand(&mut self, enabled: bool) {
        self.tcp_streamer.set_capture_demand(enabled)
    }

    fn set_capture_degraded(&mut self, degraded: bool) {
        self.tcp_streamer.set_capture_degraded(degraded)
    }

    fn set_mix_settings(
        &mut self,
        clients: Vec<String>,
        gains: HashMap<String, f32>,
        mutes: Vec<String>,
    ) {
        self.tcp_streamer.set_mix_settings(clients, gains, mutes)
    }

    fn status(&self) -> StreamerMsg {
        if self.tcp_streamer.is_streaming() {
            StreamerMsg::Connected {
                ip: self.tcp_streamer.peer_addr().map(|peer| peer.ip()),
                port: Some(self.tcp_streamer.port),
                mode: ConnectionMode::Auto,
                path: self.path(),
                client: None,
            }
        } else {
            StreamerMsg::Listening {
                // The bind is wildcard; the address worth showing is the one
                // the phone dials when the cable is out.
                ip: self.fallback_ip,
                port: Some(self.tcp_streamer.port),
            }
        }
    }
}

impl Drop for AutoStreamer {
    fn drop(&mut self) {
        self.device_watch.abort();
        let ports = self.ports.clone();
        tokio::spawn(async move {
            let lane_ports = ports.lock().map(|map| map.lane_ports()).unwrap_or_default();
            let devices = adb_streamer::get_wired_devices().await.unwrap_or_default();

            for device_id in devices {
                remove_port_tunnels(&device_id, &lane_ports).await;
            }
        });
    }
}

#[cfg(test)]
mod wake_gate_tests {
    use super::*;

    #[test]
    fn first_wake_is_immediate_and_the_next_one_waits() {
        let mut gate = WakeGate::default();
        let t0 = Instant::now();

        assert!(gate.allow("serial", t0));
        assert!(!gate.allow("serial", t0 + Duration::from_secs(5)));
        assert!(gate.allow("serial", t0 + Duration::from_secs(10)));
    }

    #[test]
    fn every_wake_doubles_the_window_up_to_ten_minutes() {
        let mut gate = WakeGate::default();
        let t0 = Instant::now();

        assert!(gate.allow("s", t0));
        // second wake: first interval is 10s
        assert!(gate.allow("s", t0 + Duration::from_secs(10)));
        // third wake: 30s after the second
        assert!(!gate.allow("s", t0 + Duration::from_secs(30)));
        assert!(gate.allow("s", t0 + Duration::from_secs(40)));
        // fourth wake: 2min after the third
        assert!(!gate.allow("s", t0 + Duration::from_secs(140)));
        assert!(gate.allow("s", t0 + Duration::from_secs(160)));
        // fifth wake: 10min after the fourth — the ladder's top rung, not the
        // quiet reset
        assert!(!gate.allow("s", t0 + Duration::from_secs(700)));
        assert!(gate.allow("s", t0 + Duration::from_secs(760)));
        // the top rung still holds after it was reached once
        assert!(!gate.allow("s", t0 + Duration::from_secs(770)));
        assert!(!gate.allow("s", t0 + Duration::from_secs(1000)));
        assert!(gate.allow("s", t0 + Duration::from_secs(1360)));
        assert!(!gate.allow("s", t0 + Duration::from_secs(1365)));
    }

    #[test]
    fn a_long_quiet_spell_resets_the_streak() {
        let mut gate = WakeGate::default();
        let t0 = Instant::now();
        assert!(gate.allow("s", t0));
        assert!(gate.allow("s", t0 + Duration::from_secs(10)));

        // fifteen minutes after the last wake — longer than the top rung — the
        // serial starts over at the 10s interval
        assert!(gate.allow("s", t0 + Duration::from_secs(910)));
        assert!(!gate.allow("s", t0 + Duration::from_secs(915)));
    }

    #[test]
    fn serials_do_not_share_the_budget() {
        let mut gate = WakeGate::default();
        let t0 = Instant::now();

        assert!(gate.allow("a", t0));
        assert!(gate.allow("b", t0));
        assert!(!gate.allow("a", t0 + Duration::from_secs(5)));
        assert!(gate.allow("b", t0 + Duration::from_secs(10)));
    }
}
