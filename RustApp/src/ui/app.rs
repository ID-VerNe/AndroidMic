use std::{
    fmt::{Debug, Display},
    net::IpAddr,
};

use chrono::Local;
use cpal::{
    Device, Host,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use local_ip_address::list_afinet_netifas;
use notify_rust::Notification;
use tokio::sync::mpsc::Sender;

use cosmic::{
    Application, ApplicationExt, Element,
    app::{Core, Settings, Task},
    executor,
    iced::{Size, Subscription, futures::StreamExt, window},
    iced_widget::scrollable,
    theme,
    widget::markdown,
};

#[cfg(target_os = "linux")]
use cpal::HostId;

use super::{
    message::{AppMsg, ConfigMsg, TargetChoice},
    tray::{SystemTray, SystemTrayMsg, SystemTrayStream, TrayAction, TrayMenuState},
    view::{main_window, settings_window},
    wave::AudioWave,
};

use crate::{
    audio::{AudioPacketFormat, AudioProcessParams, playout},
    config::{
        AppTheme, AudioFormat, ChannelCount, Config, ConnectionMode, NetworkAdapter, SampleRate,
    },
    fl,
    on_demand::{WatcherStream, WatcherUpdate, spawn_watcher},
    single_instance,
    streamer::{
        self, CaptureLinkStatus, ClientInfo, ConnectOption, DEFAULT_PC_PORT, MIX_MAX_LANES,
        StreamerCommand, StreamerMsg, TransportPath,
    },
    ui::view::{SCROLLABLE_ID, about_window},
    update::{UpdateCheck, UpdatePhase, UpdateState},
    utils::APP_ID,
    window_icon,
};
use zconf::ConfigManager;

pub fn run_ui(flags: Flags) {
    let settings = Settings::default()
        .no_main_window(true)
        // The app lives in the tray: closing the main window must hide it,
        // not destroy it or exit the process. Otherwise the framework's
        // default `exit_on_close` drops the winit window before
        // `on_close_requested` can route the close to `HideWindow`.
        .exit_on_close(false)
        .theme(to_cosmic_theme(&flags.config.data().theme));

    cosmic::app::run::<AppState>(settings, flags).unwrap();
}

#[derive(Clone)]
pub struct AudioDevice {
    pub device: Device,
    pub name: String,
    pub id: String,
}

impl Debug for AudioDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioDevice")
            .field("name", &self.name)
            .finish()
    }
}

impl Display for AudioDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name)
    }
}

impl PartialEq for AudioDevice {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl AudioDevice {
    fn new(device: Device) -> anyhow::Result<Self> {
        let desc = device.description()?;
        let id = device.id()?;

        Ok(Self {
            name: desc
                .extended()
                .next()
                .map(String::from)
                .unwrap_or(desc.name().to_owned()),
            id: id.to_string(),
            device,
        })
    }
}

fn get_audio_devices(audio_host: &Host) -> Vec<AudioDevice> {
    audio_host
        .output_devices()
        .unwrap()
        .filter_map(|device| AudioDevice::new(device).ok())
        .collect()
}

/// 设置页的初始目标列表：当前配置 + 最近 LAN 客户端，等 `adb devices`
/// 异步刷新后再补上设备型号。
fn initial_target_choices(config: &Config) -> Vec<TargetChoice> {
    let mut choices = vec![TargetChoice::AnyPhone];
    for raw in &config.connection_target.preferred {
        if let Some(choice) = TargetChoice::from_spec(raw)
            && !choices.contains(&choice)
        {
            choices.push(choice);
        }
    }
    for ip in &config.connection_target.recent_lan {
        let choice = TargetChoice::Lan(*ip);
        if !choices.contains(&choice) {
            choices.push(choice);
        }
    }
    choices
}

/// 刷新目标列表：`adb devices -l` + 最近 LAN 客户端。
///
/// `include_wireless` 只在手动 ADB 模式为 true；Auto 模式不会为无线调试
/// 设备建 tunnel，列出它们只会得到永远无法命中的选项。
async fn fetch_target_choices(
    recent_lan: Vec<IpAddr>,
    include_wireless: bool,
) -> Vec<TargetChoice> {
    let mut choices = vec![TargetChoice::AnyPhone];

    #[cfg(feature = "adb")]
    {
        for (serial, model) in streamer::probe_adb_targets(!include_wireless).await {
            choices.push(TargetChoice::Adb { serial, model });
        }
    }

    for ip in recent_lan {
        let choice = TargetChoice::Lan(ip);
        if !choices.contains(&choice) {
            choices.push(choice);
        }
    }
    choices
}

/// capacity of the buffer between the network and the player, the player keeps
/// the actual latency at `Config::target_latency_ms`
const SHARED_BUF_SIZE_S: f32 = 2.;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    Default,
    WaitingOnStatus,
    Connected,
    Listening,
}

/// Debounced demand reported by the PC session watcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WatcherState {
    /// Watcher has not reported yet.
    #[default]
    Unknown,
    /// No local client is recording; phone may stay idle.
    DemandOff,
    /// A real local client is actively recording.
    DemandOn,
    /// Watcher could not watch the endpoint; fail open to always-on.
    Degraded,
}

/// Last capture state handed to the transport, used to drop duplicate pushes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureCmdState {
    /// Probe source unavailable: fail open to always-on capture.
    Degraded,
    /// Healthy watcher snapshot with the given demand.
    Demand(bool),
}

/// Map a watcher state onto the capture state the transport should be in.
/// `Unknown` means "no snapshot yet", so nothing is pushed.
fn capture_target(state: WatcherState) -> Option<CaptureCmdState> {
    match state {
        WatcherState::Unknown => None,
        WatcherState::Degraded => Some(CaptureCmdState::Degraded),
        WatcherState::DemandOn => Some(CaptureCmdState::Demand(true)),
        WatcherState::DemandOff => Some(CaptureCmdState::Demand(false)),
    }
}

/// Commands needed to move the transport to `next`.
///
/// `prev == None` always emits the full set: either nothing was pushed yet, or
/// the previous push was dropped and has to be replayed. The order
/// (`Degraded` first, then `Demand`) matches what the runner expects: a healthy
/// snapshot clears a previous degradation before applying the demand.
fn capture_cmds(prev: Option<CaptureCmdState>, next: CaptureCmdState) -> Vec<StreamerCommand> {
    if prev == Some(next) {
        return Vec::new();
    }
    match next {
        CaptureCmdState::Degraded => vec![StreamerCommand::SetCaptureDegraded(true)],
        CaptureCmdState::Demand(enabled) => vec![
            StreamerCommand::SetCaptureDegraded(false),
            StreamerCommand::SetCaptureDemand(enabled),
        ],
    }
}

/// Commands to push for `next`, honouring the duplicate filter unless `force`.
///
/// `force` is used by the Ready-time replay: the previous push may have been
/// dropped while the transport was not ready, so even an unchanged value has to
/// be re-sent.
fn capture_cmds_for(
    sent: Option<CaptureCmdState>,
    next: CaptureCmdState,
    force: bool,
) -> Vec<StreamerCommand> {
    capture_cmds(if force { None } else { sent }, next)
}

/// Four on-demand UI states shown in the main window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnDemandView {
    /// Negotiation linked, but no local client is recording right now.
    Standby,
    /// Linked and a local client is recording: the phone is capturing.
    Capturing,
    /// Watcher/source degraded: fallback to legacy always-on capture.
    Degraded,
    /// Legacy peer (no matching ack): fallback to always-on capture.
    Legacy,
}

/// Whether the mode carries the on-demand control channel over a TCP-ish
/// transport. `Auto` does: it is the same `TcpStreamer` on a wildcard socket.
fn is_adb_mode(mode: ConnectionMode) -> bool {
    #[cfg(feature = "adb")]
    {
        matches!(mode, ConnectionMode::Adb | ConnectionMode::Auto)
    }
    #[cfg(not(feature = "adb"))]
    {
        let _ = mode;
        false
    }
}

/// Whether the mode is the automatic policy. Only `Auto` can lose the wired
/// path while staying connected, so only it gets the transition message.
#[cfg(feature = "adb")]
fn is_auto_mode(mode: ConnectionMode) -> bool {
    matches!(mode, ConnectionMode::Auto)
}

#[cfg(not(feature = "adb"))]
fn is_auto_mode(_mode: ConnectionMode) -> bool {
    false
}

/// The manual transport to restore when the user leaves `Automatic`. `Auto`
/// itself is a policy over transports, so it is never a manual choice.
fn manual_mode_of(mode: ConnectionMode) -> ConnectionMode {
    match mode {
        #[cfg(feature = "adb")]
        ConnectionMode::Auto => ConnectionMode::Tcp,
        other => other,
    }
}

/// Pure four-state resolution for the main window.
///
/// Priority: a legacy peer (no matching Hello ack) outranks the local Degraded
/// state — "旧版不支持" is a protocol incompatibility and must stay visible
/// even when the local probe source is also degraded. Degraded is reserved for
/// local probe-source problems on a supported transport; UDP/USB have no
/// control channel and fall back to the degraded always-on UI.
fn resolve_on_demand_view(
    enabled: bool,
    transport_supported: bool,
    capture_link: CaptureLinkStatus,
    watcher_state: WatcherState,
) -> Option<OnDemandView> {
    if !enabled {
        return None;
    }
    if !transport_supported {
        return Some(OnDemandView::Degraded);
    }

    match capture_link {
        CaptureLinkStatus::Legacy => Some(OnDemandView::Legacy),
        CaptureLinkStatus::Linked => match watcher_state {
            WatcherState::DemandOn => Some(OnDemandView::Capturing),
            WatcherState::Degraded => Some(OnDemandView::Degraded),
            _ => Some(OnDemandView::Standby),
        },
        CaptureLinkStatus::Inactive | CaptureLinkStatus::Negotiating => match watcher_state {
            WatcherState::Degraded => Some(OnDemandView::Degraded),
            _ => Some(OnDemandView::Standby),
        },
    }
}

fn tray_menu_state(state: ConnectionState) -> TrayMenuState {
    match state {
        ConnectionState::Default => TrayMenuState {
            connect_enabled: true,
            stop_enabled: false,
            action: TrayAction::Connect,
        },
        ConnectionState::WaitingOnStatus => TrayMenuState {
            connect_enabled: false,
            stop_enabled: false,
            action: TrayAction::None,
        },
        ConnectionState::Listening => TrayMenuState {
            connect_enabled: false,
            stop_enabled: true,
            action: TrayAction::StopListening,
        },
        ConnectionState::Connected => TrayMenuState {
            connect_enabled: false,
            stop_enabled: true,
            action: TrayAction::Disconnect,
        },
    }
}

pub struct Stream {
    pub stream: cpal::Stream,
    /// Runtime audio PC side configuration
    pub config: AudioPacketFormat,
}

pub struct AppState {
    core: Core,
    pub streamer: Option<Sender<StreamerCommand>>,
    pub config: ConfigManager<Config>,
    #[cfg(target_os = "linux")]
    pub available_hosts: Vec<HostId>,
    pub audio_host: Host,
    pub audio_devices: Vec<AudioDevice>,
    pub audio_device: Option<cpal::Device>,
    pub audio_stream: Option<Stream>,
    pub audio_wave: AudioWave,
    pub connection_state: ConnectionState,
    /// Transport the live connection actually arrived on (USB tunnel vs LAN),
    /// as reported by the transport, not read from the config.
    pub live_path: Option<TransportPath>,
    /// 当前连接手机的身份；旧手机也会有一条合成信息。
    pub live_client: Option<ClientInfo>,
    /// 设置页“目标手机”下拉项，由 `adb devices -l` + 最近 LAN 客户端组成。
    pub target_devices: Vec<TargetChoice>,
    /// 当前在线且支持时间戳混音的手机，由 streamer 推送。
    pub mix_devices: Vec<crate::streamer::MixDevice>,
    /// 各路混音的实时电平，约每 100 ms 由 streamer 推送。
    pub mix_levels: Vec<crate::streamer::MixLevel>,
    /// 设置页手动输入 LAN 目标的缓冲。
    pub target_lan_input: String,
    /// Last explicitly chosen manual transport, restored when the user leaves
    /// `Automatic`. Kept separate so the policy choice does not erase it.
    pub manual_mode: ConnectionMode,
    /// On-demand negotiation state reported by the transport.
    pub capture_link: CaptureLinkStatus,
    /// Latest demand from the PC session watcher.
    pub watcher_state: WatcherState,
    /// Capture state already delivered to the current streamer.
    capture_cmd_sent: Option<CaptureCmdState>,
    /// Dedicated watcher thread stream, when the feature is enabled.
    pub on_demand_stream: Option<WatcherStream>,
    /// Endpoint-name text input buffer (settings window).
    pub on_demand_endpoint_input: String,
    pub network_adapters: Vec<NetworkAdapter>,
    pub network_adapter: Option<NetworkAdapter>,
    pub port_input: String,
    pub main_window: Option<CustomWindow>,
    main_window_hidden: bool,
    pub settings_window: Option<CustomWindow>,
    pub about_window: Option<CustomWindow>,
    pub logs: Vec<markdown::Item>,
    log_path: String,
    pub system_tray: Option<SystemTray>,
    pub system_tray_stream: Option<SystemTrayStream>,
    has_shown_minimize_notification: bool,
    launched_automatically: bool,
    /// Windows 自动更新状态（其他平台不展示）。
    pub update: UpdateState,
}

pub struct CustomWindow {
    pub window_id: window::Id,
}

/// Forget a remembered window only when the framework reports that its id
/// actually closed. A hidden window keeps its id, so the normal hide-to-tray
/// path must not pass through here.
fn clear_window(window: &mut Option<CustomWindow>, id: window::Id) -> bool {
    if window.as_ref().is_some_and(|window| window.window_id == id) {
        *window = None;
        true
    } else {
        false
    }
}

impl AppState {
    /// 设置页当前选中的目标：取 `preferred` 的第一条，空列表是“任意手机”。
    pub fn current_target_choice(&self) -> TargetChoice {
        self.config
            .data()
            .connection_target
            .preferred
            .first()
            .and_then(|raw| TargetChoice::from_spec(raw))
            .unwrap_or(TargetChoice::AnyPhone)
    }

    /// Send a command to the streamer without panicking. Returns `false` when
    /// the streamer is not ready or its channel has been closed; the caller is
    /// responsible for resetting the UI state in that case.
    fn send_command(&mut self, cmd: StreamerCommand) -> bool {
        let Some(streamer) = self.streamer.as_ref() else {
            warn!("streamer command dropped, streamer is not ready");
            return false;
        };

        match streamer.blocking_send(cmd) {
            Ok(()) => true,
            Err(e) => {
                warn!("failed to send streamer command: {e}");
                false
            }
        }
    }

    /// 把混音设备选择与每路音量推给 streamer。
    ///
    /// 只更新 mixer lane，不走 `update_audio_stream`：后者会重建 cpal 输出流，
    /// 拖动音量滑杆时会造成明显断音。
    fn send_mix_settings(&mut self) {
        let (clients, gains, mutes) = {
            let config = self.config.data();
            (
                config.mix_clients.clone(),
                config.mix_gains.clone(),
                config.mix_mutes.clone(),
            )
        };
        self.send_command(StreamerCommand::SetMixSettings {
            clients,
            gains,
            mutes,
        });
    }

    /// Replay the latest on-demand watcher state onto the command channel.
    /// Called once the streamer sender becomes available, so an update that
    /// arrived before Ready (and would have been dropped by the ready guard)
    /// still reaches the current streamer; the runner additionally caches and
    /// replays this state onto the next Connect. The replay bypasses the
    /// duplicate filter, because the previous command may have been dropped
    /// while the sender was not ready.
    fn replay_capture_state(&mut self) {
        self.apply_capture_state(true);
    }

    /// Push the watcher state to the transport, skipping consecutive duplicates.
    ///
    /// The watcher emits a snapshot every ~100 ms; without this filter each tick
    /// produced two commands (and two info-level lines) even when nothing changed.
    fn apply_capture_state(&mut self, force: bool) {
        // Before Ready every send is dropped (and logged): skip the attempt and
        // let `replay_capture_state` deliver the state once the sender exists.
        if !force && self.streamer.is_none() {
            return;
        }

        let Some(next) = capture_target(self.watcher_state) else {
            return;
        };
        let cmds = capture_cmds_for(self.capture_cmd_sent, next, force);
        if cmds.is_empty() {
            return;
        }

        let mut delivered = true;
        for cmd in cmds {
            delivered &= self.send_command(cmd);
        }
        if delivered {
            self.capture_cmd_sent = Some(next);
        }
    }

    /// Bring the UI back to the disconnected state after the streamer task is
    /// gone or its command channel broke.
    fn reset_stream_state(&mut self) {
        self.connection_state = ConnectionState::Default;
        self.live_path = None;
        self.live_client = None;
        self.audio_stream = None;
        self.audio_wave.clear();
        self.capture_link = CaptureLinkStatus::Inactive;
        self.capture_cmd_sent = None;
        // 旧 streamer 的设备列表已经失效，新 streamer 可能不再上报空列表。
        self.mix_devices.clear();
        self.mix_levels.clear();
        self.sync_tray();
    }

    /// 发起一次 `latest.json` 检查。`silent` 为定时检查：失败不改变展示状态。
    fn start_update_check(&mut self, silent: bool) -> Task<AppMsg> {
        self.update.begin_check(silent);
        let current = self.update.current_version.clone();
        Task::perform(
            async move { crate::update::check(&current).await },
            |result| cosmic::Action::App(AppMsg::Config(ConfigMsg::UpdateCheckDone(result))),
        )
    }

    /// 下载并校验安装包；成功后进入「已下载」状态，等待用户确认安装。
    fn start_update_download(&mut self, check: UpdateCheck) -> Task<AppMsg> {
        let asset = check.asset.clone();
        self.update.phase = UpdatePhase::Downloading(check);
        Task::perform(
            async move { crate::update::download(&asset).await },
            |result| cosmic::Action::App(AppMsg::Config(ConfigMsg::UpdateDownloadDone(result))),
        )
    }

    fn update_audio_stream(&mut self) -> Task<AppMsg> {
        if self.connection_state != ConnectionState::Connected {
            return Task::none();
        }
        let (producer, consumer) = playout::channel(self.get_shared_buf_size());
        let config = self.config.data().clone();

        match self.create_audio_stream(consumer, true) {
            Ok(audio_config) => {
                if !self.send_command(StreamerCommand::ReconfigureStream {
                    buff: producer,
                    audio_params: AudioProcessParams::new(audio_config, config),
                    is_window_visible: self.main_window_visible(),
                }) {
                    self.reset_stream_state();
                    return self.add_log("streamer is not available; connection reset");
                }

                Task::none()
            }
            Err(e) => {
                error!("failed to start audio stream: {e}");
                let _ = self.disconnect();
                self.add_log(&e.to_string())
            }
        }
    }

    fn add_log(&mut self, log: &str) -> Task<AppMsg> {
        self.logs.extend(markdown::parse(log));
        scrollable::snap_to(SCROLLABLE_ID.clone(), scrollable::RelativeOffset::END)
    }

    fn get_shared_buf_size(&self) -> usize {
        // in samples, the player reads interleaved f32 frames
        let size = ((self.config.data().sample_rate.to_number() as f32
            * self.config.data().channel_count.to_number() as f32)
            * SHARED_BUF_SIZE_S)
            .ceil() as usize;
        info!("shared buf size: {size}");

        size
    }

    fn connect(&mut self) -> Task<AppMsg> {
        let config = self.config.data().clone();
        let (producer, consumer) = playout::channel(self.get_shared_buf_size());

        let audio_config = match self.create_audio_stream(consumer, false) {
            Ok(audio_config) => audio_config,
            Err(e) => {
                error!("failed to start audio stream: {e}");
                return self.add_log(&e.to_string());
            }
        };

        let connect_options = match config.connection_mode {
            ConnectionMode::Tcp => {
                let Some(ip) = config.ip_or_default() else {
                    let e = "no address ip found";

                    error!("failed to start audio stream: {e}");
                    return self.add_log(e);
                };

                ConnectOption::Tcp {
                    ip,
                    port: config.port,
                    keepalive: config.tcp_keepalive,
                    on_demand_enabled: config.on_demand_capture.enabled,
                    target: config.connection_target.clone(),
                }
            }
            ConnectionMode::Udp => {
                let Some(ip) = config.ip_or_default() else {
                    let e = "no address ip found";

                    error!("failed to start audio stream: {e}");
                    return self.add_log(e);
                };
                ConnectOption::Udp {
                    ip,
                    port: config.port,
                }
            }
            #[cfg(feature = "adb")]
            ConnectionMode::Adb => ConnectOption::Adb {
                port: config.port,
                keepalive: config.tcp_keepalive,
                on_demand_enabled: config.on_demand_capture.enabled,
                target: config.connection_target.clone(),
            },
            #[cfg(feature = "adb")]
            ConnectionMode::Auto => {
                let fallback_ip = config.ip.or_else(|| local_ip_address::local_ip().ok());
                if fallback_ip.is_none() {
                    warn!("no LAN address available: the phone can only reach this PC over USB");
                }
                ConnectOption::Auto {
                    port: config.port,
                    keepalive: config.tcp_keepalive,
                    on_demand_enabled: config.on_demand_capture.enabled,
                    fallback_ip,
                    target: config.connection_target.clone(),
                }
            }
            #[cfg(feature = "usb")]
            ConnectionMode::Usb => ConnectOption::Usb,
        };

        self.connection_state = ConnectionState::WaitingOnStatus;
        self.sync_tray();
        // A fresh streamer starts empty: the first watcher snapshot must always
        // be delivered, even if the value matches the previous connection.
        self.capture_cmd_sent = None;

        if !self.send_command(StreamerCommand::Connect {
            connect_options,
            buff: producer,
            audio_params: AudioProcessParams::new(audio_config, config),
            is_window_visible: self.main_window_visible(),
        }) {
            self.reset_stream_state();
            return self.add_log("streamer is not available; connection reset");
        }

        Task::none()
    }

    fn disconnect(&mut self) -> Task<AppMsg> {
        let _ = self.send_command(StreamerCommand::Stop);
        self.connection_state = ConnectionState::Default;
        self.live_path = None;
        self.audio_stream = None;
        self.audio_wave.clear();
        self.capture_link = CaptureLinkStatus::Inactive;
        // The next session starts on a fresh streamer; `connect()` resets this
        // as well, keep both paths identical.
        self.capture_cmd_sent = None;
        self.mix_devices.clear();
        self.mix_levels.clear();

        self.sync_tray();

        Task::none()
    }

    /// Status line shared by the main window, the tray menu and the tray
    /// tooltip. While connected it names the live transport, because with
    /// `Automatic` the config no longer says which path audio is taking.
    pub fn status_text(&self) -> String {
        match self.connection_state {
            ConnectionState::Default => fl!("state_disconnected"),
            ConnectionState::WaitingOnStatus => fl!("waiting"),
            ConnectionState::Listening => fl!("state_listening"),
            ConnectionState::Connected => {
                let path = match self.live_path {
                    Some(TransportPath::Wired) => fl!("path_usb"),
                    Some(TransportPath::Lan(ip)) => {
                        let ip = ip.to_string();
                        fl!("path_wifi", ip = ip)
                    }
                    None => String::new(),
                };
                let client = self
                    .live_client
                    .as_ref()
                    .filter(|client| !client.name.trim().is_empty());

                match client {
                    Some(client) if client.fallback => fl!(
                        "state_connected_fallback",
                        name = client.name.clone(),
                        path = path
                    ),
                    Some(client) => {
                        fl!(
                            "state_connected_client",
                            name = client.name.clone(),
                            path = path
                        )
                    }
                    None => match self.live_path {
                        Some(_) => fl!("state_connected_path", path = path),
                        None => fl!("state_connected"),
                    },
                }
            }
        }
    }

    /// Sync the tray menu with `connection_state`, the single source of truth
    /// shared with the main window.
    fn sync_tray(&mut self) {
        let menu_state = tray_menu_state(self.connection_state);
        let status = self.status_text();
        let stop_label = match menu_state.action {
            TrayAction::StopListening => fl!("tray_stop_listening"),
            _ => fl!("tray_disconnect"),
        };

        if let Some(system_tray) = self.system_tray.as_mut() {
            system_tray.update_menu_state(
                &status,
                menu_state.connect_enabled,
                menu_state.stop_enabled,
                &stop_label,
            );
        }
    }

    fn main_window_visible(&self) -> bool {
        self.main_window.is_some() && !self.main_window_hidden
    }

    /// Derived four-state on-demand view for the main window. `None` means the
    /// feature is disabled and the legacy always-on UI applies.
    pub fn on_demand_view(&self) -> Option<OnDemandView> {
        let mode = self.config.data().connection_mode;
        let transport_supported = mode == ConnectionMode::Tcp || is_adb_mode(mode);
        resolve_on_demand_view(
            self.config.data().on_demand_capture.enabled,
            transport_supported,
            self.capture_link,
            self.watcher_state,
        )
    }

    fn open_main_window(&mut self) -> Task<AppMsg> {
        let mut commands = Vec::new();
        let settings = window::Settings {
            // 600 was too short for the settings column once the automatic
            // transport added the mode hints: the column measured ~590 logical
            // pixels, so the Connect button and the status line fell outside the
            // window and the column had to scroll. 700 leaves ~10 px of slack.
            size: Size::new(800.0, 700.0),
            position: window::Position::Centered,
            icon: window_icon!("icon"),
            // Intercept the close request so on_close_requested can hide the
            // window to the tray instead of letting the framework destroy it.
            exit_on_close_request: false,
            ..Default::default()
        };

        let (window_id, command) = cosmic::iced::window::open(settings);

        commands.push(command.map(|_| cosmic::action::Action::None));

        commands.push(self.set_window_title(fl!("main_window_title"), window_id));

        self.main_window = Some(CustomWindow { window_id });
        self.main_window_hidden = false;
        // `start_minimized` can open the main window after a Connect already
        // carried `is_window_visible = false`; tell the streamer the window
        // exists now so the waveform preview resumes without a reconnect.
        if self.streamer.is_some() {
            self.send_command(StreamerCommand::SetWindowVisible(true));
        }

        Task::batch(commands)
    }
}

pub struct Flags {
    pub config: ConfigManager<Config>,
    pub config_path: String,
    pub log_path: String,
    pub launched_automatically: bool,
}

// used because the markdown parsing only detect https links
const HTTPS_PREFIX_WORKAROUND: &str = "https://-file-";

const LOG_PATH_WORKAROUND: &str = constcat::concat!(HTTPS_PREFIX_WORKAROUND, "log");
const CONFIG_PATH_WORKAROUND: &str = constcat::concat!(HTTPS_PREFIX_WORKAROUND, "config");

impl Application for AppState {
    type Executor = executor::Default;

    type Flags = Flags;

    type Message = AppMsg;

    const APP_ID: &'static str = APP_ID;

    fn core(&self) -> &cosmic::app::Core {
        &self.core
    }

    fn style(&self) -> Option<cosmic::iced_runtime::Appearance> {
        Some(cosmic::style::iced::application::appearance(
            &cosmic::theme::Theme::dark(),
        ))
    }

    fn core_mut(&mut self) -> &mut cosmic::app::Core {
        &mut self.core
    }

    fn init(
        core: cosmic::app::Core,
        flags: Self::Flags,
    ) -> (Self, cosmic::app::Task<Self::Message>) {
        // initialize audio device
        let audio_host = cpal::default_host();

        let audio_devices = get_audio_devices(&audio_host);
        let audio_device = match &flags.config.data().device_id {
            Some(id) => {
                match audio_devices
                    .iter()
                    .find(|audio_device| &audio_device.id == id)
                {
                    Some(audio_device) => Some(audio_device.device.clone()),
                    None => {
                        warn!("can't find audio device {}", id);
                        audio_host.default_output_device()
                    }
                }
            }
            None => audio_host.default_output_device(),
        };

        // initialize network adapter
        let network_adapters = list_afinet_netifas()
            .unwrap()
            .iter()
            .filter(|(_, ip)| ip.is_ipv4())
            .map(|(name, ip)| NetworkAdapter {
                name: name.clone(),
                ip: *ip,
            })
            .collect::<Vec<_>>();
        let network_adapter = match &flags.config.data().ip_or_default() {
            Some(ip) => match network_adapters.iter().find(|adapter| adapter.ip == *ip) {
                Some(adapter) => Some(adapter.clone()),
                None => {
                    warn!("can't find network adapter for IP {}", ip);
                    network_adapters.first().cloned()
                }
            },
            None => None,
        };

        // initialize system tray
        let (system_tray, system_tray_stream) = match SystemTray::new() {
            Ok((mut tray, stream)) => {
                tray.update_menu_state(
                    &fl!("state_disconnected"),
                    true,
                    false,
                    &fl!("tray_disconnect"),
                );
                (Some(tray), Some(stream))
            }
            Err(e) => {
                error!("failed to create system tray: {e}");
                (None, None)
            }
        };

        let mut commands = Vec::new();

        let config = flags.config.data().clone();
        let on_demand_stream = if config.on_demand_capture.enabled {
            Some(spawn_watcher(&config.on_demand_capture))
        } else {
            None
        };
        let on_demand_endpoint_input = config.on_demand_capture.endpoint_id.clone();
        let mut app = Self {
            core,
            audio_stream: None,
            streamer: None,
            config: flags.config,
            audio_device,
            #[cfg(target_os = "linux")]
            available_hosts: cpal::available_hosts(),
            audio_host,
            audio_devices,
            audio_wave: AudioWave::new(),
            connection_state: ConnectionState::Default,
            live_path: None,
            live_client: None,
            target_devices: initial_target_choices(&config),
            mix_devices: Vec::new(),
            mix_levels: Vec::new(),
            target_lan_input: String::new(),
            manual_mode: manual_mode_of(config.connection_mode),
            capture_link: CaptureLinkStatus::Inactive,
            watcher_state: WatcherState::Unknown,
            capture_cmd_sent: None,
            on_demand_stream,
            on_demand_endpoint_input,
            network_adapters,
            network_adapter,
            port_input: config.port.to_string(),
            main_window: None,
            main_window_hidden: false,
            settings_window: None,
            about_window: None,
            logs: Vec::new(),
            log_path: flags.log_path.clone(),
            system_tray,
            system_tray_stream,
            has_shown_minimize_notification: false,
            launched_automatically: flags.launched_automatically,
            update: UpdateState::default(),
        };

        commands
            .push(app.add_log(format!("app version: `{}`", env!("CARGO_PKG_VERSION")).as_str()));
        commands.push(
            app.add_log(
                format!(
                    "config path: [{}]({CONFIG_PATH_WORKAROUND})",
                    flags.config_path
                )
                .as_str(),
            ),
        );
        commands.push(
            app.add_log(format!("log path: [{}]({LOG_PATH_WORKAROUND})", flags.log_path).as_str()),
        );
        info!("app version: {}", env!("CARGO_PKG_VERSION"));
        info!("config path: {}", flags.config_path);
        info!("log path: {}", flags.log_path);

        // linux has no "launched automatically" authostart flow, so the
        // start minimized setting always applies there
        #[cfg(target_os = "linux")]
        if !app.config.data().start_minimized {
            commands.push(app.open_main_window());
        }

        #[cfg(not(target_os = "linux"))]
        if !flags.launched_automatically || !app.config.data().start_minimized {
            commands.push(app.open_main_window());
        }

        match single_instance::stream() {
            Ok(stream) => {
                commands.push(cosmic::iced::task::Task::run(stream, |event| match event {
                    single_instance::IpcEvent::Show => cosmic::Action::App(AppMsg::ShowWindow),
                }));
            }
            Err(e) => {
                error!("can't create ipc stream {e}")
            }
        }

        (app, Task::batch(commands))
    }

    fn update(&mut self, message: Self::Message) -> Task<Self::Message> {
        let config = self.config.data();

        match message {
            AppMsg::ChangeConnectionMode(connection_mode) => {
                let previous_mode = self.config.data().connection_mode;

                // Selecting the already active mode is a no-op. Rebuilding the
                // streamer here would unnecessarily drop a live connection.
                if previous_mode == connection_mode {
                    return Task::none();
                }

                self.config.update(|config| {
                    config.connection_mode = connection_mode;
                });

                // Coming back from `Automatic` must restore the transport the
                // user last chose by hand, not a hardcoded default.
                #[cfg(feature = "adb")]
                if !matches!(connection_mode, ConnectionMode::Auto) {
                    self.manual_mode = connection_mode;
                }
                #[cfg(not(feature = "adb"))]
                {
                    self.manual_mode = connection_mode;
                }

                // A mode change while Listening/Connected/WaitingOnStatus must
                // not leave the old streamer alive. Otherwise the old mode keeps
                // its listener (ADB binds 127.0.0.1 and installs `adb reverse`),
                // the UI stays in the old state, and the phone has no listener
                // for the newly selected mode.
                if self.connection_state != ConnectionState::Default {
                    let auto_connect = self.config.data().auto_connect;
                    info!(
                        "connection mode changed from {previous_mode} to {connection_mode}; resetting active streamer"
                    );
                    // disconnect() only queues Stop and resets UI state; no task
                    // needs to be polled.
                    let _ = self.disconnect();

                    if auto_connect {
                        return self.connect();
                    }
                }
            }
            AppMsg::RefreshAudioDevices => {
                #[cfg(not(target_os = "linux"))]
                let audio_host = cpal::default_host();

                #[cfg(target_os = "linux")]
                let audio_host =
                    cpal::host_from_id(self.audio_host.id()).unwrap_or(cpal::default_host());

                self.audio_devices = get_audio_devices(&audio_host);
            }
            AppMsg::RefreshNetworkAdapters => {
                let network_adapters = list_afinet_netifas()
                    .unwrap()
                    .iter()
                    .filter(|(_, ip)| ip.is_ipv4())
                    .map(|(name, ip)| NetworkAdapter {
                        name: name.clone(),
                        ip: *ip,
                    })
                    .collect::<Vec<_>>();
                self.network_adapters = network_adapters;
            }
            AppMsg::Streamer(streamer_msg) => match streamer_msg {
                StreamerMsg::Error(e) => {
                    self.connection_state = ConnectionState::Default;
                    self.live_path = None;
                    self.live_client = None;
                    self.audio_stream = None;
                    self.audio_wave.clear();
                    self.mix_devices.clear();
                    self.mix_levels.clear();
                    self.sync_tray();
                    return self.add_log(&e);
                }
                StreamerMsg::Listening { ip, port } => {
                    // A cable pull shows up as a drop to `Listening` while the
                    // wildcard listener stays up; say so once, next to the log
                    // line the phone's own fallback produces.
                    // Only `Automatic` can lose the wired path while the app
                    // keeps listening; a manual transport dropping is a plain
                    // disconnect and must not claim a fallback is happening.
                    let lost_wired_path = is_auto_mode(config.connection_mode)
                        && self.live_path == Some(TransportPath::Wired)
                        && self.connection_state == ConnectionState::Connected;

                    if let Some(audio_stream) = self.audio_stream.as_ref() {
                        if let Err(e) = audio_stream.stream.pause() {
                            error!("{e}");
                        }
                    }
                    self.audio_wave.clear();

                    self.connection_state = ConnectionState::Listening;
                    self.live_path = None;
                    self.live_client = None;
                    self.sync_tray();

                    if lost_wired_path {
                        info!("USB link lost, waiting for the phone to reconnect over Wi-Fi");
                    }

                    if let (Some(ip), Some(port)) = (ip, port) {
                        info!("listening on {ip}:{port}");
                        let mut log = format!("Listening on `{ip}:{port}`");
                        if lost_wired_path {
                            log.push_str("\n\n");
                            log.push_str(&fl!("usb_link_lost"));
                        }
                        return self.add_log(&log);
                    }

                    if lost_wired_path {
                        return self.add_log(&fl!("usb_link_lost"));
                    }
                }
                StreamerMsg::Connected {
                    ip: _,
                    port: _,
                    mode: _,
                    path,
                    client,
                } => {
                    if let Some(audio_stream) = self.audio_stream.as_ref() {
                        if let Err(e) = audio_stream.stream.play() {
                            error!("{e}");
                        }
                    }

                    self.connection_state = ConnectionState::Connected;
                    self.live_path = path;
                    self.live_client = client.clone();
                    if let Some(TransportPath::Lan(ip)) = path
                        && !self
                            .config
                            .data()
                            .connection_target
                            .recent_lan
                            .contains(&ip)
                    {
                        self.config.update(|c| c.connection_target.remember_lan(ip));
                    }
                    self.sync_tray();
                    let status = self.status_text();

                    if !self.main_window_visible() {
                        // show notification when app is minimized
                        let _ = Notification::new()
                            .summary("AndroidMic")
                            .body(status.as_str())
                            .auto_icon()
                            .show()
                            .map_err(|e| {
                                error!("failed to show notification: {e}");
                            });
                    }

                    info!("{status}");
                    return self.add_log(&status);
                }
                StreamerMsg::UpdateAudioWave { data } => {
                    self.audio_wave.write_chunk(&data);
                }
                StreamerMsg::Ready(sender) => {
                    self.streamer = Some(sender);
                    // ADB mode starts the device watcher immediately: the whole
                    // point of the feature is plugging the cable in without
                    // clicking Connect on the PC.
                    if config.auto_connect || is_adb_mode(config.connection_mode) {
                        // Replay any watcher update that arrived before the
                        // channel was ready; the runner re-caches and replays
                        // it on Connect.
                        self.replay_capture_state();
                        return self.connect();
                    }
                    self.replay_capture_state();
                }
                StreamerMsg::CaptureLink(status) => {
                    self.capture_link = status;
                    match status {
                        CaptureLinkStatus::Linked => info!("on-demand capture linked"),
                        CaptureLinkStatus::Legacy => {
                            info!("legacy peer; on-demand capture falls back to always-on")
                        }
                        _ => {}
                    }
                }
                StreamerMsg::MixDevices(devices) => {
                    self.mix_devices = devices;
                }
                StreamerMsg::MixLevels(levels) => {
                    self.mix_levels = levels;
                }
            },
            AppMsg::OnDemand(update) => match update {
                WatcherUpdate::Demand(active) => {
                    self.watcher_state = if active {
                        WatcherState::DemandOn
                    } else {
                        WatcherState::DemandOff
                    };
                    // A healthy snapshot clears any previous degradation, then
                    // the debounced demand applies. The transport ignores this
                    // until the control channel is linked; a legacy peer simply
                    // stays always-on. Snapshots arrive every ~100 ms, so the
                    // push is filtered: only real changes reach the transport.
                    self.apply_capture_state(false);
                }
                WatcherUpdate::Degraded(error) => {
                    warn!("on-demand watcher degraded ({error:?}); forcing always-on");
                    self.watcher_state = WatcherState::Degraded;
                    // Fail open end-to-end: the probe source is unavailable, so
                    // the phone must keep capturing. The degraded flag forces
                    // `Control(true)` (and a `capture_enabled=true` Hello); a
                    // later Demand snapshot clears it once the source recovers.
                    self.apply_capture_state(false);
                }
            },
            AppMsg::Device(audio_device) => {
                self.audio_device = Some(audio_device.device.clone());
                self.config
                    .update(|c| c.device_id = Some(audio_device.id.clone()));
                return self.update_audio_stream();
            }
            #[cfg(target_os = "linux")]
            AppMsg::SelectedHost(selected_host) => {
                self.audio_host = cpal::host_from_id(selected_host).unwrap_or(cpal::default_host());
                self.audio_devices = get_audio_devices(&self.audio_host);
            }
            AppMsg::Adapter(adapter) => {
                self.config.update(|c| c.ip = Some(adapter.ip));
                self.network_adapter = Some(adapter.clone());
                return self.add_log(format!("Selected network adapter: {adapter}").as_str());
            }
            AppMsg::Connect => {
                return self.connect();
            }
            AppMsg::Stop => {
                return self.disconnect();
            }
            AppMsg::ToggleSettingsWindow => match &self.settings_window {
                Some(settings_window) => {
                    let id = settings_window.window_id;
                    self.settings_window = None;
                    return cosmic::iced::runtime::task::effect(
                        cosmic::iced::runtime::Action::Window(window::Action::Close(id)),
                    );
                }
                None => {
                    let settings = window::Settings {
                        size: Size::new(500.0, 600.0),
                        position: window::Position::Centered,
                        icon: window_icon!("icon"),
                        ..Default::default()
                    };

                    let (new_id, command) = cosmic::iced::window::open(settings);
                    self.settings_window = Some(CustomWindow { window_id: new_id });
                    let set_window_title =
                        self.set_window_title(fl!("settings_window_title"), new_id);
                    let config = self.config.data();
                    let recent_lan = config.connection_target.recent_lan.clone();
                    let include_wireless = config.connection_mode == ConnectionMode::Adb;
                    let refresh_targets = Task::perform(
                        fetch_target_choices(recent_lan, include_wireless),
                        |choices| {
                            cosmic::Action::App(AppMsg::Config(ConfigMsg::TargetDevices(choices)))
                        },
                    );
                    return command
                        .map(|_| cosmic::action::Action::None)
                        .chain(set_window_title)
                        .chain(refresh_targets);
                }
            },
            AppMsg::Config(msg) => match msg {
                ConfigMsg::PortTextInput(text) => {
                    self.port_input = text;
                }
                ConfigMsg::PortSave => {
                    let port = if self.port_input.is_empty() {
                        DEFAULT_PC_PORT
                    } else {
                        match self.port_input.parse() {
                            Ok(p) => p,
                            Err(_) => {
                                self.port_input = DEFAULT_PC_PORT.to_string();
                                self.config.update(|c| c.port = DEFAULT_PC_PORT);
                                return self.add_log(
                                    format!(
                                        "Invalid port number, using default {}",
                                        DEFAULT_PC_PORT
                                    )
                                    .as_str(),
                                );
                            }
                        }
                    };
                    self.config.update(|c| c.port = port);
                    self.port_input = port.to_string();
                    return self.add_log(format!("Changed port to {}", port).as_str());
                }

                ConfigMsg::SampleRate(sample_rate) => {
                    self.config.update(|s| s.sample_rate = sample_rate);
                    return self.update_audio_stream();
                }
                ConfigMsg::ChannelCount(channel_count) => {
                    self.config.update(|s| s.channel_count = channel_count);
                    return self.update_audio_stream();
                }
                ConfigMsg::AudioFormat(audio_format) => {
                    self.config.update(|s| s.audio_format = audio_format);
                    return self.update_audio_stream();
                }
                ConfigMsg::StartAtLogin(start_at_login) => {
                    crate::start_at_login::start_at_login(start_at_login, &mut self.config);
                }
                ConfigMsg::AutoConnect(auto_connect) => {
                    self.config.update(|s| s.auto_connect = auto_connect);
                }
                ConfigMsg::UseRecommendedFormat => {
                    if let Some(device) = &self.audio_device
                        && let Ok(format) = device.default_output_config()
                    {
                        info!(
                            "using recommended audio format: sample rate = {}, channels = {}, audio format = {}",
                            format.sample_rate(),
                            format.channels(),
                            format.sample_format()
                        );
                        self.config.update(|s| {
                            s.sample_rate =
                                SampleRate::from_number(format.sample_rate()).unwrap_or_default();
                            s.channel_count =
                                ChannelCount::from_number(format.channels()).unwrap_or_default();
                            s.audio_format = AudioFormat::from_cpal_format(format.sample_format())
                                .unwrap_or_default();
                        });
                        return self.update_audio_stream();
                    }
                }
                ConfigMsg::ResetDenoiseSettings => {
                    self.config.update(|c| c.reset_denoise_settings());
                }
                ConfigMsg::DeNoise(denoise) => {
                    self.config.update(|c| c.denoise = denoise);
                    return self.update_audio_stream();
                }
                ConfigMsg::Theme(app_theme) => {
                    let cmd = cosmic::command::set_theme(to_cosmic_theme(&app_theme));
                    self.config.update(|s| s.theme = app_theme);
                    return cmd;
                }
                ConfigMsg::ToggleAboutWindow => match &self.about_window {
                    Some(about_window) => {
                        let id = about_window.window_id;
                        self.about_window = None;
                        return cosmic::iced::runtime::task::effect(
                            cosmic::iced::runtime::Action::Window(window::Action::Close(id)),
                        );
                    }
                    None => {
                        let settings = window::Settings {
                            size: Size::new(500.0, 600.0),
                            position: window::Position::Centered,
                            icon: window_icon!("icon"),
                            ..Default::default()
                        };

                        let (new_id, command) = cosmic::iced::window::open(settings);
                        self.about_window = Some(CustomWindow { window_id: new_id });
                        let set_window_title = self.set_window_title(fl!("about"), new_id);
                        return command
                            .map(|_| cosmic::action::Action::None)
                            .chain(set_window_title);
                    }
                },
                ConfigMsg::Amplify(amplify) => {
                    self.config.update(|c| c.amplify = amplify);
                    return self.update_audio_stream();
                }
                ConfigMsg::AmplifyValue(amplify_value) => {
                    self.config.update(|c| c.amplify_value = amplify_value);
                    return self.update_audio_stream();
                }
                ConfigMsg::MixMode(mix_mode) => {
                    self.config.update(|c| c.mix_mode = mix_mode);
                    return self.update_audio_stream();
                }
                ConfigMsg::MixClientToggle {
                    client_id,
                    selected,
                } => {
                    self.config.update(|c| {
                        c.mix_clients.retain(|id| id != &client_id);
                        // 超过路数上限的勾选直接忽略，UI 仍按配置显示。
                        if selected && c.mix_clients.len() < MIX_MAX_LANES {
                            c.mix_clients.push(client_id);
                        }
                    });
                    self.send_mix_settings();
                }
                ConfigMsg::MixGain { client_id, gain } => {
                    // 拖动期间只改内存并即时下发，避免每次滑杆事件都序列化写盘。
                    self.config.update_without_write(|c| {
                        c.mix_gains.insert(client_id, gain);
                    });
                    self.send_mix_settings();
                }
                ConfigMsg::MixGainCommit { client_id, gain } => {
                    self.config.update(|c| {
                        c.mix_gains.insert(client_id, gain);
                    });
                }
                ConfigMsg::MixMuteToggle { client_id, muted } => {
                    self.config.update(|c| {
                        c.mix_mutes.retain(|id| id != &client_id);
                        if muted {
                            c.mix_mutes.push(client_id);
                        }
                    });
                    self.send_mix_settings();
                }
                ConfigMsg::TargetLatency(target_latency_ms) => {
                    self.config
                        .update(|c| c.target_latency_ms = target_latency_ms);
                }
                // rebuilding the stream on every slider step would glitch
                ConfigMsg::TargetLatencyApply => {
                    return self.update_audio_stream();
                }
                ConfigMsg::DeNoiseKind(denoise_kind) => {
                    self.config.update(|c| c.denoise_kind = denoise_kind);
                    return self.update_audio_stream();
                }
                ConfigMsg::SpeexNoiseSuppress(speex_noise_suppress) => {
                    self.config
                        .update(|c| c.speex_noise_suppress = speex_noise_suppress);
                    return self.update_audio_stream();
                }
                ConfigMsg::SpeexVADEnabled(speex_vad_enabled) => {
                    self.config
                        .update(|c| c.speex_vad_enabled = speex_vad_enabled);
                    return self.update_audio_stream();
                }
                ConfigMsg::SpeexVADThreshold(speex_vad_threshold) => {
                    self.config
                        .update(|c| c.speex_vad_threshold = speex_vad_threshold as u32);
                    return self.update_audio_stream();
                }
                ConfigMsg::SpeexAGCEnabled(speex_agc_enabled) => {
                    self.config
                        .update(|c| c.speex_agc_enabled = speex_agc_enabled);
                    return self.update_audio_stream();
                }
                ConfigMsg::SpeexAGCTarget(speex_agc_target) => {
                    self.config
                        .update(|c| c.speex_agc_target = speex_agc_target as u32);
                    return self.update_audio_stream();
                }
                ConfigMsg::SpeexDereverbEnabled(speex_dereverb_enabled) => {
                    self.config
                        .update(|c| c.speex_dereverb_enabled = speex_dereverb_enabled);
                    return self.update_audio_stream();
                }
                ConfigMsg::SpeexDereverbLevel(speex_dereverb_level) => {
                    self.config
                        .update(|c| c.speex_dereverb_level = speex_dereverb_level);
                    return self.update_audio_stream();
                }
                ConfigMsg::PostAudioEffect(post_effect) => {
                    self.config.update(|c| c.post_effect = post_effect);
                    return self.update_audio_stream();
                }
                ConfigMsg::StartMinimized(start_minimized) => {
                    self.config.update(|s| s.start_minimized = start_minimized);
                }
                ConfigMsg::OnDemandEnabled(enabled) => {
                    self.config
                        .update(|c| c.on_demand_capture.enabled = enabled);
                }
                ConfigMsg::OnDemandEndpointInput(text) => {
                    self.on_demand_endpoint_input = text;
                }
                ConfigMsg::OnDemandEndpointSave => {
                    let endpoint = self.on_demand_endpoint_input.trim().to_owned();
                    self.config
                        .update(|c| c.on_demand_capture.endpoint_id = endpoint);
                }
                ConfigMsg::TargetSelected(choice) => {
                    let preferred: Vec<String> = choice.spec().into_iter().collect();
                    self.config
                        .update(|c| c.connection_target.preferred = preferred);
                }
                ConfigMsg::TargetFallbackAny(enabled) => {
                    self.config
                        .update(|c| c.connection_target.fallback_any = enabled);
                }
                ConfigMsg::TargetLanInput(text) => {
                    self.target_lan_input = text;
                }
                ConfigMsg::TargetLanApply => match self.target_lan_input.trim().parse::<IpAddr>() {
                    Ok(ip) => {
                        self.config
                            .update(|c| c.connection_target.preferred = vec![format!("lan:{ip}")]);
                        let choice = TargetChoice::Lan(ip);
                        if !self.target_devices.contains(&choice) {
                            self.target_devices.push(choice);
                        }
                        self.target_lan_input.clear();
                    }
                    Err(_) => {
                        return self.add_log(&fl!("target_lan_invalid"));
                    }
                },
                ConfigMsg::RefreshTargetDevices => {
                    let config = self.config.data();
                    let recent_lan = config.connection_target.recent_lan.clone();
                    let include_wireless = config.connection_mode == ConnectionMode::Adb;
                    return Task::perform(
                        fetch_target_choices(recent_lan, include_wireless),
                        |choices| {
                            cosmic::Action::App(AppMsg::Config(ConfigMsg::TargetDevices(choices)))
                        },
                    );
                }
                ConfigMsg::TargetDevices(choices) => {
                    self.target_devices = choices;
                }
                ConfigMsg::CheckUpdate => {
                    if self.update.can_check() {
                        return self.start_update_check(false);
                    }
                }
                ConfigMsg::DownloadUpdate => {
                    if let UpdatePhase::Available(check) = &self.update.phase {
                        let check = check.clone();
                        return self.start_update_download(check);
                    }
                }
                ConfigMsg::InstallUpdate => {
                    #[cfg(target_os = "windows")]
                    if let UpdatePhase::Ready { setup, .. } = &self.update.phase {
                        let setup = setup.clone();
                        let result = std::env::current_exe()
                            .map_err(|e| format!("无法定位当前程序：{e}"))
                            .and_then(|exe| crate::update::updater::launch_installer(&setup, &exe));
                        match result {
                            Ok(()) => {
                                return Task::done(cosmic::Action::App(AppMsg::Exit));
                            }
                            Err(e) => {
                                error!("failed to launch updater: {e}");
                                self.update.phase = UpdatePhase::Failed { message: e };
                            }
                        }
                    }
                }
                ConfigMsg::UpdateCheckDone(result) => {
                    self.update.last_checked = Some(Local::now());
                    match result {
                        Ok(Some(check)) => {
                            info!(
                                "update available: {} -> {}",
                                self.update.current_version, check.version
                            );
                            self.update.phase = UpdatePhase::Available(check);
                        }
                        Ok(None) => {
                            self.update.phase = UpdatePhase::UpToDate;
                        }
                        Err(e) => {
                            // 定时检查失败只记日志并保留原状态；手动检查才展示错误。
                            warn!("update check failed: {e}");
                            if !self.update.finish_silent_failure() {
                                self.update.phase = UpdatePhase::Failed { message: e };
                            }
                        }
                    }
                }
                ConfigMsg::UpdateDownloadDone(result) => {
                    let version = match &self.update.phase {
                        UpdatePhase::Downloading(check) => check.version.to_string(),
                        _ => String::new(),
                    };
                    match result {
                        Ok(setup) if !version.is_empty() => {
                            info!("update downloaded: {version} -> {setup:?}");
                            self.update.phase = UpdatePhase::Ready { version, setup };
                        }
                        Ok(_) => {
                            self.update.phase = UpdatePhase::Idle;
                        }
                        Err(e) => {
                            error!("update download failed: {e}");
                            self.update.phase = UpdatePhase::Failed { message: e };
                        }
                    }
                }
            },
            AppMsg::HideWindow => {
                let mut effects = Vec::new();

                if let Some(main_window) = &self.main_window {
                    effects.push(cosmic::iced_runtime::task::effect(
                        cosmic::iced::runtime::Action::Window(window::Action::ChangeMode(
                            main_window.window_id,
                            window::Mode::Hidden,
                        )),
                    ));
                    self.main_window_hidden = true;
                }
                self.send_command(StreamerCommand::SetWindowVisible(false));
                if let Some(settings_window) = &self.settings_window {
                    effects.push(cosmic::iced_runtime::task::effect(
                        cosmic::iced::runtime::Action::Window(window::Action::Close(
                            settings_window.window_id,
                        )),
                    ));
                    self.settings_window = None;
                }
                if let Some(about_window) = &self.about_window {
                    effects.push(cosmic::iced_runtime::task::effect(
                        cosmic::iced::runtime::Action::Window(window::Action::Close(
                            about_window.window_id,
                        )),
                    ));
                    self.about_window = None;
                }

                if !self.launched_automatically && !self.has_shown_minimize_notification {
                    let _ = Notification::new()
                        .summary("AndroidMic")
                        .body(&fl!("minimized_to_tray"))
                        .auto_icon()
                        .show()
                        .map_err(|e| {
                            error!("failed to show notification: {e}");
                        });
                    self.has_shown_minimize_notification = true;
                }

                return cosmic::iced_runtime::Task::batch(effects);
            }
            AppMsg::Menu(menu_msg) => match menu_msg {
                super::message::MenuMsg::ClearLogs => self.logs.clear(),
            },
            AppMsg::LinkClicked(mut url) => {
                if url.starts_with(CONFIG_PATH_WORKAROUND) {
                    url = self.config.path().to_str().unwrap_or_default().to_string();
                }

                if url.starts_with(LOG_PATH_WORKAROUND) {
                    url = self.log_path.clone();
                }

                info!("open: {url}");

                if let Err(e) = open::that(url) {
                    error!("{e}");
                }
            }
            AppMsg::SystemTray(tray_msg) => match tray_msg {
                SystemTrayMsg::Show => {
                    if let Some(main_window) = &self.main_window {
                        let window_id = main_window.window_id;
                        self.main_window_hidden = false;
                        self.send_command(StreamerCommand::SetWindowVisible(true));

                        return Task::batch(vec![
                            cosmic::iced_runtime::task::effect(
                                cosmic::iced::runtime::Action::Window(window::Action::ChangeMode(
                                    window_id,
                                    window::Mode::Windowed,
                                )),
                            ),
                            cosmic::iced_runtime::task::effect(
                                cosmic::iced::runtime::Action::Window(window::Action::GainFocus(
                                    window_id,
                                )),
                            ),
                        ]);
                    } else {
                        return self.open_main_window();
                    }
                }
                SystemTrayMsg::Exit => {
                    return cosmic::iced_runtime::task::effect(cosmic::iced::runtime::Action::Exit);
                }
                SystemTrayMsg::Connect => return self.connect(),
                SystemTrayMsg::Disconnect => return self.disconnect(),
            },
            AppMsg::WindowClosed(id) => {
                if clear_window(&mut self.main_window, id) {
                    self.main_window_hidden = false;
                    self.send_command(StreamerCommand::SetWindowVisible(false));
                    info!("main window was closed; cleared the remembered window id");
                }
                clear_window(&mut self.settings_window, id);
                clear_window(&mut self.about_window, id);
            }
            AppMsg::ShowWindow => {
                if let Some(main_window) = &self.main_window {
                    let window_id = main_window.window_id;
                    self.main_window_hidden = false;
                    self.send_command(StreamerCommand::SetWindowVisible(true));

                    return Task::batch(vec![
                        cosmic::iced_runtime::task::effect(cosmic::iced::runtime::Action::Window(
                            window::Action::ChangeMode(window_id, window::Mode::Windowed),
                        )),
                        cosmic::iced_runtime::task::effect(cosmic::iced::runtime::Action::Window(
                            window::Action::GainFocus(window_id),
                        )),
                    ]);
                } else {
                    return self.open_main_window();
                }
            }
            AppMsg::ScheduledUpdateCheck => {
                // 开发版不自动检查：避免 debug 包被正式安装包覆盖。
                #[cfg(target_os = "windows")]
                if !cfg!(debug_assertions) && self.update.can_check() {
                    return self.start_update_check(true);
                }
            }
            AppMsg::Exit => {
                return cosmic::iced_runtime::task::effect(cosmic::iced::runtime::Action::Exit);
            }
        }

        Task::none()
    }

    fn view(&self) -> Element<'_, Self::Message> {
        self.view_window(self.core.main_window_id().unwrap())
    }

    fn view_window(&self, id: window::Id) -> Element<'_, Self::Message> {
        if let Some(window) = &self.settings_window
            && window.window_id == id
        {
            return settings_window(self).map(AppMsg::Config);
        }
        if let Some(window) = &self.main_window
            && window.window_id == id
        {
            return main_window(self);
        }

        if let Some(window) = &self.about_window
            && window.window_id == id
        {
            return about_window();
        }

        cosmic::widget::text(format!("no view for window {id:?}")).into()
    }

    fn subscription(&self) -> cosmic::iced::Subscription<Self::Message> {
        #[allow(unused_mut)]
        let mut subscriptions = vec![Subscription::run(|| streamer::sub().map(AppMsg::Streamer))];

        // With `exit_on_close_request: false` on the main window, the platform
        // forwards `CloseRequested` here instead of dropping the winit window.
        // Translate it into the existing hide-to-tray message. Secondary
        // windows keep the framework default and never forward this event.
        let close_requested = cosmic::iced_futures::event::listen_with(|event, _, _| match event {
            cosmic::iced::Event::Window(window::Event::CloseRequested) => Some(AppMsg::HideWindow),
            _ => None,
        });
        subscriptions.push(close_requested);

        // Hiding the main window keeps its winit surface alive, so the normal
        // close path above does not reach this. If a surface is actually
        // destroyed, forget its id or a later Show would target a dead window.
        subscriptions.push(window::close_events().map(AppMsg::WindowClosed));

        if let Some(system_tray_stream) = &self.system_tray_stream {
            subscriptions.push(Subscription::run_with_id(
                "system-tray",
                system_tray_stream.clone().sub().map(AppMsg::SystemTray),
            ));
        }

        if let Some(on_demand_stream) = &self.on_demand_stream {
            subscriptions.push(Subscription::run_with_id(
                "on-demand-watcher",
                on_demand_stream.clone().sub().map(AppMsg::OnDemand),
            ));
        }

        // Windows：启动 30 秒后静默检查一次，之后每 24 小时一次。
        #[cfg(target_os = "windows")]
        subscriptions.push(Subscription::run(update_check_stream));

        Subscription::batch(subscriptions)
    }

    fn on_close_requested(&self, id: window::Id) -> Option<Self::Message> {
        if let Some(window) = &self.settings_window
            && window.window_id == id
        {
            return Some(AppMsg::ToggleSettingsWindow);
        }
        if let Some(window) = &self.about_window
            && window.window_id == id
        {
            return Some(AppMsg::Config(ConfigMsg::ToggleAboutWindow));
        }
        if let Some(window) = &self.main_window
            && window.window_id == id
        {
            return Some(AppMsg::HideWindow);
        }

        None
    }
}

/// 启动延迟检查 + 每 24 小时一次。检查本身失败只影响设置页状态。
#[cfg(target_os = "windows")]
fn update_check_stream() -> impl cosmic::iced::futures::Stream<Item = AppMsg> {
    async_stream::stream! {
        tokio::time::sleep(crate::update::CHECK_DELAY).await;
        yield AppMsg::ScheduledUpdateCheck;
        loop {
            tokio::time::sleep(crate::update::CHECK_INTERVAL).await;
            yield AppMsg::ScheduledUpdateCheck;
        }
    }
}

fn to_cosmic_theme(theme: &AppTheme) -> theme::Theme {
    match theme {
        AppTheme::Dark => theme::Theme::dark(),
        AppTheme::Light => theme::Theme::light(),
        AppTheme::HighContrastDark => theme::Theme::dark_hc(),
        AppTheme::HighContrastLight => theme::Theme::light_hc(),
        AppTheme::System => theme::system_preference(),
    }
}

#[cfg(test)]
mod tray_menu_state_tests {
    use super::*;

    #[test]
    fn maps_all_connection_states() {
        let cases = [
            (ConnectionState::Default, true, false, TrayAction::Connect),
            (
                ConnectionState::WaitingOnStatus,
                false,
                false,
                TrayAction::None,
            ),
            (
                ConnectionState::Listening,
                false,
                true,
                TrayAction::StopListening,
            ),
            (
                ConnectionState::Connected,
                false,
                true,
                TrayAction::Disconnect,
            ),
        ];

        for (state, connect_enabled, stop_enabled, action) in cases {
            let menu = tray_menu_state(state);

            assert_eq!(menu.connect_enabled, connect_enabled);
            assert_eq!(menu.stop_enabled, stop_enabled);
            assert_eq!(menu.action, action);
        }
    }
}

#[cfg(test)]
mod on_demand_view_tests {
    use super::*;

    #[test]
    fn legacy_peer_outranks_local_degraded() {
        // A release/legacy phone that never answers the Hello shows "旧版不
        // 支持" even when the local watcher is degraded too.
        assert_eq!(
            resolve_on_demand_view(
                true,
                true,
                CaptureLinkStatus::Legacy,
                WatcherState::Degraded
            ),
            Some(OnDemandView::Legacy)
        );
        assert_eq!(
            resolve_on_demand_view(
                true,
                true,
                CaptureLinkStatus::Legacy,
                WatcherState::DemandOff
            ),
            Some(OnDemandView::Legacy)
        );
    }

    #[test]
    fn degraded_is_local_only_on_supported_transport() {
        assert_eq!(
            resolve_on_demand_view(
                true,
                true,
                CaptureLinkStatus::Linked,
                WatcherState::Degraded
            ),
            Some(OnDemandView::Degraded)
        );
        assert_eq!(
            resolve_on_demand_view(
                true,
                true,
                CaptureLinkStatus::Negotiating,
                WatcherState::Degraded
            ),
            Some(OnDemandView::Degraded)
        );
    }

    #[test]
    fn linked_state_follows_watcher_demand() {
        assert_eq!(
            resolve_on_demand_view(
                true,
                true,
                CaptureLinkStatus::Linked,
                WatcherState::DemandOn
            ),
            Some(OnDemandView::Capturing)
        );
        assert_eq!(
            resolve_on_demand_view(
                true,
                true,
                CaptureLinkStatus::Linked,
                WatcherState::DemandOff
            ),
            Some(OnDemandView::Standby)
        );
        assert_eq!(
            resolve_on_demand_view(
                true,
                true,
                CaptureLinkStatus::Negotiating,
                WatcherState::Unknown
            ),
            Some(OnDemandView::Standby)
        );
    }

    #[test]
    fn unsupported_transport_falls_back_to_degraded_ui() {
        assert_eq!(
            resolve_on_demand_view(
                true,
                false,
                CaptureLinkStatus::Inactive,
                WatcherState::Unknown
            ),
            Some(OnDemandView::Degraded)
        );
    }

    #[test]
    fn disabled_feature_has_no_on_demand_view() {
        assert_eq!(
            resolve_on_demand_view(
                false,
                true,
                CaptureLinkStatus::Linked,
                WatcherState::DemandOn
            ),
            None
        );
    }
}

#[cfg(test)]
mod window_registry_tests {
    use super::*;

    #[test]
    fn clears_only_the_matching_window() {
        let id = window::Id::unique();
        let other = window::Id::unique();
        let mut slot = Some(CustomWindow { window_id: id });

        assert!(!clear_window(&mut slot, other));
        assert!(slot.is_some());

        assert!(clear_window(&mut slot, id));
        assert!(slot.is_none());
    }

    #[test]
    fn clearing_an_empty_slot_is_a_noop() {
        let mut slot = None;
        assert!(!clear_window(&mut slot, window::Id::unique()));
        assert!(slot.is_none());
    }
}

#[cfg(test)]
mod capture_cmd_tests {
    use super::*;

    fn target(state: WatcherState) -> CaptureCmdState {
        capture_target(state).expect("watcher state must map to a capture target")
    }

    /// Compare commands by their `Debug` rendering: `StreamerCommand` carries
    /// non-`PartialEq` payloads (playout writers, cpal params).
    fn cmds(prev: Option<CaptureCmdState>, next: CaptureCmdState) -> Vec<String> {
        capture_cmds(prev, next)
            .iter()
            .map(|c| format!("{c:?}"))
            .collect()
    }

    fn cmds_for(sent: Option<CaptureCmdState>, next: CaptureCmdState, force: bool) -> Vec<String> {
        capture_cmds_for(sent, next, force)
            .iter()
            .map(|c| format!("{c:?}"))
            .collect()
    }

    #[test]
    fn unknown_watcher_state_pushes_nothing() {
        assert_eq!(capture_target(WatcherState::Unknown), None);
    }

    #[test]
    fn first_snapshot_emits_degraded_then_demand() {
        assert_eq!(
            cmds(None, target(WatcherState::DemandOn)),
            vec![
                "SetCaptureDegraded(false)".to_string(),
                "SetCaptureDemand(true)".to_string()
            ]
        );
    }

    #[test]
    fn force_ignores_the_duplicate_filter() {
        // Ready-time replay: the previous push may have been dropped, so an
        // unchanged value still has to reach the transport
        let state = target(WatcherState::DemandOff);
        assert!(cmds_for(Some(state), state, false).is_empty());
        assert_eq!(
            cmds_for(Some(state), state, true),
            vec![
                "SetCaptureDegraded(false)".to_string(),
                "SetCaptureDemand(false)".to_string()
            ]
        );
    }

    #[test]
    fn repeated_snapshot_is_dropped() {
        let state = target(WatcherState::DemandOff);
        assert!(cmds(Some(state), state).is_empty());
    }

    #[test]
    fn demand_flip_emits_both_commands() {
        assert_eq!(
            cmds(
                Some(target(WatcherState::DemandOff)),
                target(WatcherState::DemandOn)
            ),
            vec![
                "SetCaptureDegraded(false)".to_string(),
                "SetCaptureDemand(true)".to_string()
            ]
        );
    }

    #[test]
    fn degraded_only_pushes_the_degraded_flag() {
        assert_eq!(
            cmds(
                Some(target(WatcherState::DemandOn)),
                target(WatcherState::Degraded)
            ),
            vec!["SetCaptureDegraded(true)".to_string()]
        );
    }

    #[test]
    fn recovery_from_degraded_restores_demand() {
        assert_eq!(
            cmds(
                Some(target(WatcherState::Degraded)),
                target(WatcherState::DemandOff)
            ),
            vec![
                "SetCaptureDegraded(false)".to_string(),
                "SetCaptureDemand(false)".to_string()
            ]
        );
    }

    #[test]
    fn degraded_repeat_is_dropped() {
        let state = target(WatcherState::Degraded);
        assert!(cmds(Some(state), state).is_empty());
    }
}

#[cfg(test)]
mod auto_mode_tests {
    use super::*;

    #[cfg(feature = "adb")]
    #[test]
    fn auto_mode_carries_the_capture_control_channel() {
        // `Auto` is the same TCP streamer on a wildcard socket, so the on-demand
        // gate and the startup auto-listen must treat it like `Adb`, not like
        // UDP/USB.
        assert!(is_adb_mode(ConnectionMode::Auto));
        assert!(!is_adb_mode(ConnectionMode::Tcp));
        assert!(!is_adb_mode(ConnectionMode::Udp));
    }

    #[cfg(feature = "adb")]
    #[test]
    fn leaving_auto_restores_the_last_manual_transport() {
        assert_eq!(manual_mode_of(ConnectionMode::Auto), ConnectionMode::Tcp);
        assert_eq!(manual_mode_of(ConnectionMode::Udp), ConnectionMode::Udp);
        #[cfg(feature = "usb")]
        assert_eq!(manual_mode_of(ConnectionMode::Usb), ConnectionMode::Usb);
        assert_eq!(manual_mode_of(ConnectionMode::Adb), ConnectionMode::Adb);
    }
}
