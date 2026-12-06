use std::{
    collections::{BTreeMap, VecDeque},
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use futures::{SinkExt, StreamExt, future::BoxFuture, stream::FuturesUnordered};
use prost::Message;
use socket2::{SockRef, TcpKeepalive};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
    sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
};
use tokio_util::codec::{Framed, LengthDelimitedCodec};

use crate::{
    audio::{
        asrc::PacketTiming,
        dump::MixDump,
        mixer::{MIX_TICK_MS, Mixer, interleave},
        process::{ProcessCache, process_audio_packet_buffer},
    },
    config::{ConnectionMode, ConnectionTargetConfig, TargetPeer, TcpKeepaliveConfig},
    streamer::{
        CHECK_1, CHECK_2, CaptureLinkStatus, ClientInfo, MIX_MAX_LANES, MixDevice, MixLevel,
        StreamerMsg, WriteError,
        message::{
            CaptureControl, CaptureEnvelope, CaptureHello, CaptureHelloAck, CaptureReject,
            ClientHello, IdentityRequest, RejectReason, capture_envelope::Payload,
        },
    },
};

use super::{AudioPacketMessage, AudioStream, ConnectError, StreamerTrait, TransportPath};

/// 握手（CHECK_1 / CHECK_2）的上限。端口扫描或半开连接不能卡住整个会话循环。
const MAX_WAIT_TIME: Duration = Duration::from_millis(1500);

/// On-demand capture protocol version spoken by this PC build.
const CAPTURE_PROTOCOL_VERSION: u32 = 1;
/// Capability bit0: on-demand capture.
const CAPABILITIES_ON_DEMAND: u32 = 1;
/// Capability bit1: 音频包携带 seq 与采集时间戳，可参与多路混音。
const CAPABILITIES_TIMESTAMPED_AUDIO: u32 = 2;
/// 电平上报间隔；UI 电平条按这个节奏刷新。
const MIX_LEVEL_INTERVAL_MS: u64 = 100;
/// 混音 tick 迟到多久算异常：事件循环被阻塞才会出现，是长跑要抓的信号。
const MIX_TICK_LATE_WARN_MS: u64 = 50;
/// 一次循环里最多补几个到期的混音 tick；防止长时间停摆后集中补帧。
const MAX_MIX_CATCHUP: usize = 5;
/// 落后超过这个量就不逐 tick 追，直接重新对齐（刚启用混音、长时间停摆）。
const MIX_TICK_RESYNC_MS: u64 = 200;
/// 单个事件的处理耗时超过它就记录，用来定位卡顿来源。
const EVENT_SLOW_WARN_MS: u64 = 40;

/// 只测量、不监听：`ANDROIDMIC_MUTE_MONITOR=1` 时混音结果只写入 dump，
/// 送给输出流的是等长静音。避免长跑时把麦克风输入外放到扬声器。
fn monitor_muted() -> bool {
    static MUTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *MUTED.get_or_init(|| {
        std::env::var("ANDROIDMIC_MUTE_MONITOR")
            .map(|value| value != "0")
            .unwrap_or(false)
    })
}
/// How long the PC waits for a matching `CaptureHelloAck` before treating the
/// peer as a legacy always-on phone.
const ACK_TIMEOUT: Duration = Duration::from_millis(800);

/// 身份帧的魔数前缀。
///
/// `ClientHello` / `CaptureReject` 不按普通 protobuf 帧裸发：音频帧本身也是
/// protobuf，直接 `ClientHello::decode` 会把某些音频帧误判成空消息。带前缀
/// 后只有明确支持身份的端才会发送/解析；旧 PC 从不请求身份，因此不会收到
/// 这种帧。
const IDENTITY_MAGIC: &[u8; 4] = b"AMID";
/// 等待手机 `ClientHello` 的上限。超时后按物理来源（tunnel serial / LAN IP）
/// 判定；旧手机没有身份帧，也必须在一个可预期的时间内参与活跃选择。
const IDENTITY_TIMEOUT: Duration = Duration::from_millis(800);

/// 同一时刻保留的最大 TCP 会话数（含 standby）。
pub(crate) const MAX_SESSIONS: usize = 4;
/// 允许同时在后台做 CHECK 握手的连接数。握手放在独立任务里，慢连接/端口
/// 扫描不能阻塞已有会话的帧读取。
const MAX_HANDSHAKES: usize = 8;

/// `adb serial -> 本机 loopback 端口` 的稳定分配表。
///
/// 多台有线设备各占一个 lane 端口，`adb -s <serial> reverse tcp:<port> tcp:<port>`
/// 之后，PC 侧按 accept 的监听端口就能把 loopback 连接归属到具体设备。
/// 纯逻辑（不碰 adb、不碰 socket），便于单测。
#[derive(Debug, Clone)]
pub struct ReversePortMap {
    base: u16,
    lanes: u16,
    assignments: BTreeMap<String, u16>,
}

impl ReversePortMap {
    pub fn new(base: u16, lanes: u16) -> Self {
        Self {
            base,
            lanes: lanes.max(1),
            assignments: BTreeMap::new(),
        }
    }

    /// 绑定失败降级后，用实际绑上的端口范围校正映射表。
    pub fn configure(&mut self, base: u16, lanes: u16) {
        self.base = base;
        self.lanes = lanes.max(1);
    }

    pub fn base(&self) -> u16 {
        self.base
    }

    pub fn lane_ports(&self) -> Vec<u16> {
        (0..self.lanes)
            .filter_map(|offset| self.base.checked_add(offset))
            .collect()
    }

    pub fn port_for(&self, serial: &str) -> Option<u16> {
        self.assignments.get(serial).copied()
    }

    pub fn serial_for_port(&self, port: u16) -> Option<String> {
        self.assignments
            .iter()
            .find(|(_, assigned)| **assigned == port)
            .map(|(serial, _)| serial.clone())
    }

    pub fn assignments(&self) -> Vec<(String, u16)> {
        self.assignments
            .iter()
            .map(|(serial, port)| (serial.clone(), *port))
            .collect()
    }

    /// 把 `desired` 里的 serial 稳定映射到 lane 端口。
    ///
    /// 仍然存在的设备保留旧端口；离线的回收；新设备取空闲端口。端口不够时
    /// 多出的设备拿不到端口（不建 tunnel，回落到 LAN）。
    pub fn assign(&mut self, desired: &[String]) -> Vec<(String, u16)> {
        self.assignments
            .retain(|serial, _| desired.iter().any(|wanted| wanted == serial));

        let mut assigned = Vec::new();
        for serial in desired {
            let port = match self.assignments.get(serial) {
                Some(port) => *port,
                None => {
                    let Some(port) = self.take_free_port() else {
                        continue;
                    };
                    self.assignments.insert(serial.clone(), port);
                    port
                }
            };
            assigned.push((serial.clone(), port));
        }
        assigned
    }

    fn take_free_port(&self) -> Option<u16> {
        self.lane_ports()
            .into_iter()
            .find(|port| !self.assignments.values().any(|assigned| assigned == port))
    }
}

struct ListenerLane {
    port: u16,
    listener: TcpListener,
}

/// 一条已接受、仍在线的 TCP 会话。standby 会话保持 TCP 与身份状态，只不
/// 参与音频输出。
struct Session {
    id: u64,
    framed: Framed<TcpStream, LengthDelimitedCodec>,
    peer: SocketAddr,
    /// loopback 连接从哪个 listener 端口进来，用于映射回 adb serial。
    listen_port: u16,
    /// accept 时按监听端口解析出的 adb serial；LAN 连接为 `None`。
    serial: Option<String>,
    hello: Option<ClientHello>,
    capture: CaptureChannel,
    identity: IdentityGate,
    /// 单调递增的连接序号，用于“先到先得”。
    connected_at: u64,
    /// 对端在 `CaptureHelloAck` 里声明的能力位；bit1 表示可参与混音。
    capabilities: u32,
    /// 混音模式下这一路独立的处理缓存（降噪/重采样状态按设备隔离）。
    mix_cache: ProcessCache,
}

/// 当前连接的身份判定状态。
#[derive(Debug, Clone, Copy)]
enum IdentityGate {
    /// 已请求身份，等待 `ClientHello` 或超时。
    Pending { deadline: Instant },
    /// 已做出判定（身份帧到达、物理身份直接命中或超时）。
    Resolved,
}

/// On-demand capture negotiation/control state carried on one TCP session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CaptureChannel {
    enabled: bool,
    state: CaptureLinkStatus,
    nonce: u32,
    ack_deadline: Option<Instant>,
    /// 最近一次真正写出去的控制值；`None` 表示还没发过。
    last_sent: Option<bool>,
}

impl CaptureChannel {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            state: CaptureLinkStatus::Inactive,
            nonce: 0,
            ack_deadline: None,
            last_sent: None,
        }
    }

    /// Ack did not arrive within the timeout: treat the peer as legacy and stay
    /// always-on.
    fn ack_timed_out(&mut self) {
        self.state = CaptureLinkStatus::Legacy;
        self.ack_deadline = None;
    }

    /// Whether the absolute ack deadline recorded when the Hello was sent has
    /// elapsed. The deadline is measured from the Hello, not from the last
    /// received frame: continuous audio packets must not push it back.
    fn ack_deadline_elapsed(&self, now: Instant) -> bool {
        self.state == CaptureLinkStatus::Negotiating
            && self.ack_deadline.is_some_and(|deadline| now >= deadline)
    }
}

/// Whether an ack matches the negotiated protocol version and nonce. A mismatch
/// means the peer is legacy; the read loop falls back to always-on.
fn ack_matches(ack: &CaptureHelloAck, nonce: u32) -> bool {
    ack.protocol_version == CAPTURE_PROTOCOL_VERSION && ack.nonce == nonce
}

pub struct TcpStreamer {
    ip: IpAddr,
    /// 主监听端口；其余 lane 是它之后的连续端口。
    pub port: u16,
    lanes: Vec<ListenerLane>,
    sessions: Vec<Session>,
    /// 当前唯一参与音频输出的会话。
    active: Option<u64>,
    next_session_id: u64,
    next_connected_at: u64,
    stream_config: AudioStream,
    process_cache: ProcessCache,
    keepalive: TcpKeepaliveConfig,
    /// 全局 on-demand 开关与最新需求；每个会话按自己的活跃状态下发。
    capture_enabled: bool,
    demand: bool,
    degraded: bool,
    target: ConnectionTargetConfig,
    /// `serial -> loopback lane 端口` 的共享映射，watcher 写入，本模块读取。
    ports: Arc<Mutex<ReversePortMap>>,
    /// 待上报给 UI 的消息队列（一次 `next()` 只交出一条）。
    pending: VecDeque<StreamerMsg>,
    /// 后台握手的完成通知；握手成功才带着 stream 回来。
    handshake_tx: UnboundedSender<HandshakeDone>,
    handshake_rx: UnboundedReceiver<HandshakeDone>,
    handshakes_in_flight: usize,
    /// 多路混音开关（来自音频配置）。
    mix_mode: bool,
    /// 混音器；lane 集合与在线且支持时间戳的会话保持同步。
    mixer: Mixer,
    /// 下一次混音 tick 的时间点。
    next_mix: Instant,
    /// 上一次实际混音的时间，用于按流逝时间生成帧数。
    last_mix: Instant,
    /// 用户勾选参与混音的 `client_id`（按勾选顺序）；空表示自动选择。
    mix_clients: Vec<String>,
    /// 每路混音增益（`client_id -> gain`），缺省 1.0。
    mix_gains: std::collections::HashMap<String, f32>,
    /// 静音的 `client_id` 集合。
    mix_mutes: Vec<String>,
    /// 上一次上报给 UI 的可混音设备列表，用于去重；`None` 表示还没推送过
    /// （新 streamer 的首次空列表也要推送，否则 UI 会保留旧设备）。
    last_mix_devices: Option<Vec<MixDevice>>,
    /// 下一次电平上报的时间点。
    next_level_report: Instant,
    /// 上一次上报的电平，用于去重（尤其避免重复推送空列表）。
    last_levels: Vec<MixLevel>,
    /// 独立线程驱动的混音节拍。`tokio::time` 的定时器在这个执行器里不会按期
    /// 唤醒（实测 90 s 只到 8 次），混音不能依赖它。
    mix_tick_rx: tokio::sync::mpsc::Receiver<()>,
}

/// 一次后台 CHECK 握手的结果。`stream` 为 `None` 表示握手失败/超时。
struct HandshakeDone {
    lane_index: usize,
    addr: SocketAddr,
    stream: Option<TcpStream>,
}

#[allow(clippy::too_many_arguments)]
pub async fn new(
    ip: IpAddr,
    port: u16,
    stream_config: AudioStream,
    keepalive: TcpKeepaliveConfig,
    on_demand_enabled: bool,
    target: ConnectionTargetConfig,
    lanes: u16,
    ports: Arc<Mutex<ReversePortMap>>,
) -> Result<TcpStreamer, ConnectError> {
    let mut listeners: Vec<ListenerLane> = Vec::new();
    for offset in 0..lanes.max(1) {
        // 第一条 lane 用配置端口（允许 0，由系统分配）；之后的 lane 必须紧贴
        // 实际绑上的端口，`ReversePortMap` 才能按 base+offset 精确归属设备。
        let lane_port = match listeners.first() {
            Some(first) => match first.port.checked_add(offset) {
                Some(lane_port) => lane_port,
                None => {
                    warn!("lane offset {offset} overflows the port range; stopping here");
                    break;
                }
            },
            None => port,
        };
        match bind_reusable(ip, lane_port).await {
            Ok(listener) => {
                info!("TCP server listening on {ip}:{lane_port} (lane {offset})");
                listeners.push(ListenerLane {
                    port: lane_port,
                    listener,
                });
            }
            Err(e) if offset == 0 => return Err(e),
            Err(e) => {
                // 主端口必须成功；其余 lane 被占用时到此为止，保持端口连续，
                // 否则 ReversePortMap 会把设备指到没有 listener 的端口。
                warn!(
                    "can't bind lane {ip}:{lane_port}: {e}; continuing with {} lane(s)",
                    listeners.len()
                );
                break;
            }
        }
    }

    if listeners.is_empty() {
        return Err(ConnectError::CantBindPort(
            port,
            io::Error::new(io::ErrorKind::AddrNotAvailable, "no lane could be bound"),
        ));
    }

    let base = listeners[0].port;
    if let Ok(mut map) = ports.lock() {
        map.configure(base, listeners.len() as u16);
    }

    info!(
        "tcp keepalive configured: time={}s interval={}s retries={}",
        keepalive.time_duration().as_secs(),
        keepalive.interval_duration().as_secs(),
        keepalive.retry_count()
    );

    let (handshake_tx, handshake_rx) = unbounded_channel();

    let mix_mode = stream_config.audio_params.mix_mode;
    let mix_clients = stream_config.audio_params.mix_clients.clone();
    let mix_gains = stream_config.audio_params.mix_gains.clone();
    let mix_mutes = stream_config.audio_params.mix_mutes.clone();
    if mix_mode {
        info!(
            "mix mode enabled (max {} lanes, {} selected client(s))",
            MIX_MAX_LANES,
            mix_clients.len()
        );
    }
    let mix_channels = stream_config
        .audio_params
        .target_format
        .channel_count
        .to_number() as usize;
    let mix_rate = stream_config
        .audio_params
        .target_format
        .sample_rate
        .to_number() as usize;

    let mut mixer = Mixer::new(mix_channels, mix_rate);
    if mix_mode {
        // 诊断落盘只在显式设置环境变量时启用，默认不产生任何 IO。
        if let Some(dump) = MixDump::from_env(mix_rate, mix_channels, mixer.tick_frames()) {
            info!("mix dump enabled: {}", dump.dir().display());
            mixer.enable_dump(dump);
        }
    }

    // 混音节拍放在独立 OS 线程里：不管事件循环在执行什么、`tokio::time`
    // 有没有被驱动，10 ms 一拍都按时送到。接收端随 streamer 一起销毁后，
    // 发送失败会让线程自行退出。
    let (mix_tick_tx, mix_tick_rx) = tokio::sync::mpsc::channel::<()>(1);
    let _ = std::thread::Builder::new()
        .name("mix-tick".into())
        .spawn(move || {
            let period = Duration::from_millis(MIX_TICK_MS);
            let mut next = Instant::now() + period;
            loop {
                let now = Instant::now();
                if next > now {
                    std::thread::sleep(next - now);
                }
                match mix_tick_tx.try_send(()) {
                    Ok(()) => {}
                    // 上一拍还没被取走：这一拍丢掉即可，节拍本身不会累积。
                    Err(tokio::sync::mpsc::error::TrySendError::Full(())) => {}
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(())) => break,
                }
                next += period;
                let now = Instant::now();
                if now.saturating_duration_since(next) > Duration::from_millis(MIX_TICK_RESYNC_MS) {
                    next = now + period;
                }
            }
        });

    Ok(TcpStreamer {
        ip,
        port: base,
        lanes: listeners,
        sessions: Vec::new(),
        active: None,
        next_session_id: 1,
        next_connected_at: 1,
        stream_config,
        process_cache: ProcessCache::new(),
        keepalive,
        capture_enabled: on_demand_enabled,
        demand: false,
        degraded: false,
        target,
        ports,
        pending: VecDeque::new(),
        handshake_tx,
        handshake_rx,
        handshakes_in_flight: 0,
        mix_mode,
        mixer,
        next_mix: Instant::now() + Duration::from_millis(MIX_TICK_MS),
        last_mix: Instant::now(),
        mix_clients,
        mix_gains,
        mix_mutes,
        last_mix_devices: None,
        next_level_report: Instant::now(),
        last_levels: Vec::new(),
        mix_tick_rx,
    })
}

impl TcpStreamer {
    /// 当前活跃会话的对端地址。
    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.active_session().map(|session| session.peer)
    }

    /// 是否有活跃会话在输出音频。
    pub fn is_streaming(&self) -> bool {
        self.active.is_some()
    }

    /// Whether the live connection arrived over the LAN. A loopback peer can
    /// only be the `adb reverse` tunnel, so a non-loopback peer means the phone
    /// dialled the Wi-Fi address and holds a socket this machine cannot move to
    /// the cable.
    pub fn streaming_over_lan(&self) -> bool {
        self.active_session()
            .is_some_and(|session| !session.peer.ip().is_loopback())
    }

    fn active_session(&self) -> Option<&Session> {
        let id = self.active?;
        self.sessions.iter().find(|session| session.id == id)
    }

    /// Close the active session when it rides the LAN, so the phone re-dials
    /// the tunnel. Standby sessions are left untouched.
    pub(crate) async fn drop_connection(&mut self) -> Result<Option<StreamerMsg>, ConnectError> {
        let Some(id) = self.active else {
            return Ok(None);
        };
        let Some(session) = self.sessions.iter().find(|session| session.id == id) else {
            return Ok(None);
        };
        if session.peer.ip().is_loopback() {
            return Ok(None);
        }

        info!("wired path is available; closing the active LAN session {id}");
        self.close_session(id);
        self.tick().await?;
        Ok(self.pending.pop_front())
    }

    /// Message describing one session, with the transport derived from the
    /// actual peer: a loopback accept can only have arrived through the
    /// `adb reverse` tunnel.
    fn connected_msg(&self, id: u64) -> Option<StreamerMsg> {
        let session = self.sessions.iter().find(|session| session.id == id)?;
        let peer = session.peer;
        let lan_ip = (!peer.ip().is_loopback()).then_some(peer.ip());
        let hello = session.hello.as_ref();
        let matched = self.target.match_peer(TargetPeer {
            client_id: hello.map(|hello| hello.client_id.as_str()),
            serial: session.serial.as_deref(),
            lan_ip,
        });
        let serial = session.serial.as_deref();

        Some(StreamerMsg::Connected {
            ip: Some(self.ip),
            port: Some(self.port),
            mode: ConnectionMode::Tcp,
            path: Some(if peer.ip().is_loopback() {
                TransportPath::Wired
            } else {
                TransportPath::Lan(peer.ip())
            }),
            client: Some(ClientInfo {
                client_id: hello
                    .map(|hello| hello.client_id.clone())
                    .unwrap_or_default(),
                name: hello
                    .map(|hello| hello.name.clone())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| match (serial, lan_ip) {
                        (_, Some(ip)) => ip.to_string(),
                        (Some(serial), None) => format!("USB {serial}"),
                        (None, None) => "Unknown phone".to_string(),
                    }),
                model: hello.map(|hello| hello.model.clone()).unwrap_or_default(),
                transport_hint: hello
                    .map(|hello| hello.transport_hint.clone())
                    .unwrap_or_else(|| {
                        if peer.ip().is_loopback() {
                            "usb".to_string()
                        } else {
                            "lan".to_string()
                        }
                    }),
                is_target: matched.is_target && !self.target.is_empty(),
                fallback: !matched.is_target && self.target.fallback_any,
                matched_by: matched.matched_by,
            }),
        })
    }

    fn serial_for_port(&self, port: u16) -> Option<String> {
        self.ports
            .lock()
            .ok()
            .and_then(|map| map.serial_for_port(port))
    }

    fn close_session(&mut self, id: u64) {
        if let Some(position) = self.sessions.iter().position(|session| session.id == id) {
            self.sessions.remove(position);
            self.mixer.remove_lane(id);
            info!(
                "session {id} closed; {} session(s) remaining",
                self.sessions.len()
            );
        }
    }

    /// 计算当前应活跃的会话。
    fn pick_active(&self) -> Option<u64> {
        let candidates: Vec<ActiveCandidate> = self
            .sessions
            .iter()
            .map(|session| {
                let lan_ip = (!session.peer.ip().is_loopback()).then_some(session.peer.ip());
                let matched = self.target.match_peer(TargetPeer {
                    client_id: session.hello.as_ref().map(|hello| hello.client_id.as_str()),
                    serial: session.serial.as_deref(),
                    lan_ip,
                });
                ActiveCandidate {
                    id: session.id,
                    connected_at: session.connected_at,
                    resolved: !matches!(session.identity, IdentityGate::Pending { .. }),
                    target_rank: matched.rank,
                    client_id: session
                        .hello
                        .as_ref()
                        .map(|hello| hello.client_id.clone())
                        .filter(|client_id| !client_id.is_empty()),
                }
            })
            .collect();

        pick_active(&self.target, &candidates)
    }

    /// 处理到期事件、重新选活跃、下发控制帧、上报状态变化。
    async fn tick(&mut self) -> Result<(), ConnectError> {
        let now = Instant::now();
        let mut active_went_legacy = false;

        for session in &mut self.sessions {
            if let IdentityGate::Pending { deadline } = session.identity
                && now >= deadline
            {
                session.identity = IdentityGate::Resolved;
                info!(
                    "session {} identity gate timed out; using its physical identity",
                    session.id
                );
            }

            if session.capture.ack_deadline_elapsed(now) {
                info!(
                    "no CaptureHelloAck within {ACK_TIMEOUT:?} on session {}; \
                     legacy phone, fail-open always-on",
                    session.id
                );
                session.capture.ack_timed_out();
                if self.active == Some(session.id) {
                    active_went_legacy = true;
                }
            }
        }
        if active_went_legacy {
            self.pending
                .push_back(StreamerMsg::CaptureLink(CaptureLinkStatus::Legacy));
        }

        self.refresh_active();
        self.refresh_mix_lanes();

        // 控制帧写失败会移除会话；如果刚移除的就是活跃会话，立刻重新选一次，
        // 避免 standby 要等到下一帧才被提升。
        if self.flush_controls().await? {
            self.refresh_active();
            self.refresh_mix_lanes();
            self.flush_controls().await?;
        }
        Ok(())
    }

    /// 重新计算活跃会话并上报状态变化。
    fn refresh_active(&mut self) {
        let next_active = self.pick_active();
        if next_active == self.active {
            return;
        }

        if let Some(previous) = self.active {
            info!("session {previous} -> standby");
        }
        self.active = next_active;

        match next_active {
            Some(id) => {
                info!(
                    "active -> session {id} ({} session(s) online)",
                    self.sessions.len()
                );
                self.process_cache.clear();
                if let Some(msg) = self.connected_msg(id) {
                    self.pending.push_back(msg);
                }
                let link = self
                    .sessions
                    .iter()
                    .find(|session| session.id == id)
                    .map(|session| session.capture.state);
                if let Some(state @ (CaptureLinkStatus::Linked | CaptureLinkStatus::Legacy)) = link
                {
                    self.pending.push_back(StreamerMsg::CaptureLink(state));
                }
            }
            None => {
                info!("no session left; back to listening on {}", self.port);
                self.process_cache.clear();
                self.pending.push_back(StreamerMsg::Listening {
                    ip: Some(self.ip),
                    port: Some(self.port),
                });
            }
        }
    }

    /// 同步混音 lane：在已判定身份、已 link 且声明了时间戳能力的会话里，
    /// 优先按用户勾选顺序（`mix_clients`）选路；未勾选时按目标优先级
    /// （与单活跃选主一致）取最多 `MIX_MAX_LANES` 路。
    fn refresh_mix_lanes(&mut self) {
        if !self.mix_mode {
            if !self.mixer.is_empty() {
                self.mixer.clear();
            }
            self.report_mix_levels();
            self.refresh_mix_devices();
            return;
        }

        let candidates: Vec<ActiveCandidate> = self
            .sessions
            .iter()
            .filter(|session| !matches!(session.identity, IdentityGate::Pending { .. }))
            .filter(|session| session.capture.state == CaptureLinkStatus::Linked)
            .filter(|session| session.capabilities & CAPABILITIES_TIMESTAMPED_AUDIO != 0)
            .map(|session| {
                let lan_ip = (!session.peer.ip().is_loopback()).then_some(session.peer.ip());
                let matched = self.target.match_peer(TargetPeer {
                    client_id: session.hello.as_ref().map(|hello| hello.client_id.as_str()),
                    serial: session.serial.as_deref(),
                    lan_ip,
                });
                ActiveCandidate {
                    id: session.id,
                    connected_at: session.connected_at,
                    resolved: true,
                    target_rank: matched.rank,
                    client_id: session
                        .hello
                        .as_ref()
                        .map(|hello| hello.client_id.clone())
                        .filter(|client_id| !client_id.is_empty()),
                }
            })
            .collect();

        let ids = select_mix_lane_ids(&self.target, &self.mix_clients, &candidates);

        let was_empty = self.mixer.is_empty();
        let existing: Vec<u64> = self.mixer.lane_ids().collect();
        for id in existing {
            if !ids.contains(&id) {
                info!("session {id} -> mixer lane removed");
                self.mixer.remove_lane(id);
            }
        }
        for id in ids {
            if !self.mixer.has_lane(id) {
                info!("session {id} -> mixer lane added");
            }
            // 每路音量/静音按 client_id 应用；先取出再借 lane，避免借用冲突。
            let client_id = candidates
                .iter()
                .find(|candidate| candidate.id == id)
                .and_then(|candidate| candidate.client_id.as_deref());
            let gain = client_id
                .and_then(|client_id| self.mix_gains.get(client_id))
                .copied()
                .unwrap_or(1.0);
            let muted = client_id
                .is_some_and(|client_id| self.mix_mutes.iter().any(|muted| muted == client_id));
            let lane = self.mixer.ensure_lane(id);
            lane.set_gain(gain);
            lane.set_muted(muted);
            // 诊断 dump 的 meta 需要设备身份；未启用 dump 时这只是几次空查表。
            let identity = self
                .sessions
                .iter()
                .find(|session| session.id == id)
                .and_then(|session| session.hello.as_ref());
            if let Some(hello) = identity {
                self.mixer
                    .set_dump_lane_info(id, &hello.client_id, &hello.name);
            }
        }
        if was_empty && !self.mixer.is_empty() {
            // 混音刚启用：从当下开始计时，避免首帧按历史流逝时间一次灌入一大段。
            self.last_mix = Instant::now();
        }
        // 最后一个 lane 消失（断连/关闭混音/重建 Mixer）：立刻清零 UI 电平。
        // 这里不能依赖 `was_empty`：`close_session` 可能已经先移除了 lane。
        if self.mixer.is_empty() && !self.last_levels.is_empty() {
            trace!("mix levels: cleared");
            self.last_levels.clear();
            self.pending.push_back(StreamerMsg::MixLevels(Vec::new()));
        }
        self.refresh_mix_devices();
    }

    /// 把各 lane 的区间峰值映射成 client_id 后推给 UI；无变化时不重复推送。
    fn report_mix_levels(&mut self) {
        let levels: Vec<MixLevel> = self
            .mixer
            .take_levels()
            .into_iter()
            .filter_map(|(id, peak)| {
                let client_id = self
                    .sessions
                    .iter()
                    .find(|session| session.id == id)?
                    .hello
                    .as_ref()
                    .map(|hello| hello.client_id.clone())?;
                if client_id.is_empty() {
                    return None;
                }
                Some(MixLevel { client_id, peak })
            })
            .collect();
        if levels != self.last_levels {
            trace!("mix levels: {levels:?}");
            self.last_levels = levels.clone();
            self.pending.push_back(StreamerMsg::MixLevels(levels));
        }
    }

    /// 是否由混音器决定输出。
    ///
    /// 显式勾选时即使 lane 为空也由混音器决定（选中设备离线即静音）；自动模式
    /// 下 lane 为空才回退单活跃，避免没有任何支持时间戳的手机时断音。
    fn mix_active(&self) -> bool {
        self.mix_mode && (!self.mixer.is_empty() || !self.mix_clients.is_empty())
    }

    /// 把在线且支持混音的手机列表同步给 UI；集合或 lane 状态变化时才上报，
    /// 避免每个音频帧都推消息。
    ///
    /// 用户已勾选但当前离线/不可混音的设备会以 `online = false` 的占位项补上，
    /// 否则它既不在列表里、又让 `mix_active` 保持静音，用户无法取消勾选。
    fn refresh_mix_devices(&mut self) {
        let mut devices: Vec<MixDevice> = if self.mix_mode {
            self.sessions
                .iter()
                .filter(|session| !matches!(session.identity, IdentityGate::Pending { .. }))
                .filter(|session| session.capabilities & CAPABILITIES_TIMESTAMPED_AUDIO != 0)
                .filter_map(|session| {
                    let hello = session.hello.as_ref()?;
                    if hello.client_id.is_empty() {
                        return None;
                    }
                    let name = if hello.name.is_empty() {
                        match (session.serial.as_deref(), session_lan_ip(session)) {
                            (_, Some(ip)) => ip.to_string(),
                            (Some(serial), None) => format!("USB {serial}"),
                            (None, None) => "Unknown phone".to_string(),
                        }
                    } else {
                        hello.name.clone()
                    };
                    let transport_hint = if hello.transport_hint.is_empty() {
                        if session.peer.ip().is_loopback() {
                            "usb".to_string()
                        } else {
                            "lan".to_string()
                        }
                    } else {
                        hello.transport_hint.clone()
                    };
                    Some(MixDevice {
                        client_id: hello.client_id.clone(),
                        name,
                        transport_hint,
                        in_mix: self.mixer.has_lane(session.id),
                        online: true,
                    })
                })
                .collect()
        } else {
            Vec::new()
        };

        if self.mix_mode {
            for client_id in &self.mix_clients {
                if devices.iter().any(|device| &device.client_id == client_id) {
                    continue;
                }
                // 离线占位：名字用 client_id 前缀，UI 会标注“未连接”。
                devices.push(MixDevice {
                    client_id: client_id.clone(),
                    name: client_id.chars().take(8).collect(),
                    transport_hint: String::new(),
                    in_mix: false,
                    online: false,
                });
            }
        }

        // 排序保证同一集合的每次比较稳定（会话顺序变化不应触发上报）。
        devices.sort_by(|left, right| left.client_id.cmp(&right.client_id));

        if self.last_mix_devices.as_ref() != Some(&devices) {
            self.last_mix_devices = Some(devices.clone());
            self.pending.push_back(StreamerMsg::MixDevices(devices));
        }
    }

    /// 为每个已 link 的会话下发目标采集状态：混音模式下参与 lane 的设备跟随
    /// 全局需求，其余（含单路模式的 standby）一律关闭。返回是否因写失败移除了会话。
    async fn flush_controls(&mut self) -> Result<bool, ConnectError> {
        if !self.capture_enabled && !self.mix_mode {
            return Ok(false);
        }

        let active = self.active;
        let mix_active = self.mix_active();
        let mix_lanes: Vec<u64> = self.mixer.lane_ids().collect();
        // on-demand 关闭时手机本来就常开采集，混音也按“常开”处理。
        let capture_on = !self.capture_enabled || self.demand || self.degraded;
        let mut failed = Vec::new();

        for session in &mut self.sessions {
            if session.capture.state != CaptureLinkStatus::Linked {
                continue;
            }
            let want = if mix_active {
                mix_lanes.contains(&session.id) && capture_on
            } else {
                active == Some(session.id) && capture_on
            };
            if session.capture.last_sent == Some(want) {
                continue;
            }

            let envelope = CaptureEnvelope {
                payload: Some(Payload::Control(CaptureControl { enabled: want })),
            };
            let payload = prost::bytes::Bytes::from(envelope.encode_to_vec());
            match session.framed.send(payload).await {
                Ok(()) => {
                    debug!(
                        "CaptureControl enabled={want} -> session {} (active={})",
                        session.id,
                        active == Some(session.id)
                    );
                    session.capture.last_sent = Some(want);
                }
                Err(e) => {
                    // Fail open: a control write failure keeps the session's
                    // previous capture state instead of failing the streamer.
                    warn!(
                        "failed to send CaptureControl to session {}: {e}; dropping it",
                        session.id
                    );
                    failed.push(session.id);
                }
            }
        }

        let closed_any = !failed.is_empty();
        for id in failed {
            self.close_session(id);
        }
        Ok(closed_any)
    }

    fn earliest_deadline(&self) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        for session in &self.sessions {
            let ack = (session.capture.state == CaptureLinkStatus::Negotiating)
                .then_some(session.capture.ack_deadline)
                .flatten();
            let identity = match session.identity {
                IdentityGate::Pending { deadline } => Some(deadline),
                IdentityGate::Resolved => None,
            };
            for deadline in [ack, identity].into_iter().flatten() {
                earliest = Some(earliest.map_or(deadline, |current| current.min(deadline)));
            }
        }
        earliest
    }

    /// 同时等待：任意 listener 的 accept、任意会话的下一帧、最近的 deadline。
    async fn wait_event(&mut self) -> Option<Event> {
        let deadline = self.earliest_deadline();
        let mut events: FuturesUnordered<BoxFuture<'_, Event>> = FuturesUnordered::new();

        for (index, lane) in self.lanes.iter_mut().enumerate() {
            let listener = &mut lane.listener;
            events.push(Box::pin(async move {
                Event::Accept(index, listener.accept().await)
            }));
        }
        for session in self.sessions.iter_mut() {
            let id = session.id;
            let framed = &mut session.framed;
            events.push(Box::pin(async move {
                Event::Frame(
                    id,
                    framed
                        .next()
                        .await
                        .map(|item| item.map(|buffer| buffer.freeze())),
                )
            }));
        }
        let handshake_rx = &mut self.handshake_rx;
        events.push(Box::pin(async move {
            Event::Handshake(handshake_rx.recv().await)
        }));
        if let Some(deadline) = deadline {
            events.push(Box::pin(async move {
                tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                Event::Deadline
            }));
        }
        if self.mix_mode && !self.mixer.is_empty() && !self.mix_tick_rx.is_closed() {
            // 由独立线程送来的 10 ms 节拍；关闭后不再挂这条 future，避免忙转。
            let rx = &mut self.mix_tick_rx;
            events.push(Box::pin(async move {
                let _ = rx.recv().await;
                Event::MixTick
            }));
        }

        events.next().await
    }

    async fn handle_event(&mut self, event: Event) -> Result<(), ConnectError> {
        match event {
            Event::Accept(index, result) => {
                let (stream, addr) = result.map_err(ConnectError::CantAccept)?;
                self.begin_accept(index, stream, addr);
            }
            Event::Handshake(done) => {
                self.handshakes_in_flight = self.handshakes_in_flight.saturating_sub(1);
                if let Some(done) = done {
                    self.finish_accept(done).await?;
                }
            }
            Event::Frame(id, frame) => match frame {
                Some(Ok(frame)) => self.on_frame(id, frame)?,
                Some(Err(e)) => {
                    warn!("session {id} stream error: {e}; closing it");
                    self.close_session(id);
                }
                None => {
                    info!("session {id} closed by peer");
                    self.close_session(id);
                }
            },
            // 节拍信号可能比排期早到一轮（等待建立时记的还是旧时刻），
            // 统一走 pump，未到期就不推进。
            Event::MixTick => self.pump_mix_ticks(),
            // tick() 会重新检查所有 deadline。
            Event::Deadline => {}
        }
        Ok(())
    }

    /// 接受连接后立刻把 CHECK 握手丢到独立任务里：慢连接、端口扫描不能阻塞
    /// 已有会话的帧读取。
    fn begin_accept(&mut self, lane_index: usize, mut stream: TcpStream, addr: SocketAddr) {
        if self.lanes.get(lane_index).is_none() {
            return;
        }
        if self.handshakes_in_flight >= MAX_HANDSHAKES {
            warn!("dropping {addr}: {MAX_HANDSHAKES} handshakes already in flight");
            return;
        }

        self.handshakes_in_flight += 1;
        let tx = self.handshake_tx.clone();
        tokio::spawn(async move {
            let ok = handshake(&mut stream, addr).await;
            // 失败也要回报一次，调用方才能把 in-flight 计数减回去。
            let _ = tx.send(HandshakeDone {
                lane_index,
                addr,
                stream: ok.then_some(stream),
            });
        });
    }

    async fn finish_accept(&mut self, done: HandshakeDone) -> Result<(), ConnectError> {
        let HandshakeDone {
            lane_index,
            addr,
            stream: Some(stream),
        } = done
        else {
            return Ok(());
        };
        let Some(lane_port) = self.lanes.get(lane_index).map(|lane| lane.port) else {
            return Ok(());
        };

        // Enable TCP keepalive so a peer that vanishes without sending FIN
        // (e.g. Wi-Fi turned off) is detected instead of leaving the read
        // blocked on a half-open socket.
        let keepalive = TcpKeepalive::new()
            .with_time(self.keepalive.time_duration())
            .with_interval(self.keepalive.interval_duration())
            .with_retries(self.keepalive.retry_count());
        if let Err(e) = SockRef::from(&stream).set_tcp_keepalive(&keepalive) {
            warn!(
                "failed to enable TCP keepalive ({e}); continuing without it, \
                 half-open detection relies on EOF/IO errors"
            );
        }

        let mut framed = Framed::new(stream, LengthDelimitedCodec::new());

        if self.sessions.len() >= MAX_SESSIONS {
            // 目标手机必须能随时挤进来：容量满时先驱逐一条已判定为
            // 非目标、非活跃的 standby，而不是直接 BUSY。
            if let Some(evicted) = self.evictable_standby() {
                warn!("session capacity reached; evicting standby session {evicted} for {addr}");
                self.close_session(evicted);
            } else {
                warn!(
                    "rejecting {addr}: {} sessions already online (max {MAX_SESSIONS})",
                    self.sessions.len()
                );
                let reject = CaptureReject {
                    reason: RejectReason::Busy as i32,
                };
                let mut payload = Vec::with_capacity(IDENTITY_MAGIC.len() + reject.encoded_len());
                payload.extend_from_slice(IDENTITY_MAGIC);
                reject.encode(&mut payload).ok();
                let _ = framed.send(prost::bytes::Bytes::from(payload)).await;
                return Ok(());
            }
        }

        let mut capture = CaptureChannel::new(self.capture_enabled);
        // 混音需要手机声明时间戳能力，所以即使 on-demand 关闭也要握手一次。
        if self.capture_enabled || self.mix_mode {
            capture.nonce = new_nonce();
            capture.state = CaptureLinkStatus::Negotiating;
            capture.ack_deadline = Some(Instant::now() + ACK_TIMEOUT);

            let hello = CaptureHello {
                protocol_version: CAPTURE_PROTOCOL_VERSION,
                capabilities: CAPABILITIES_ON_DEMAND,
                nonce: capture.nonce,
                capture_enabled: self.demand || self.degraded,
            };
            let envelope = CaptureEnvelope {
                payload: Some(Payload::Hello(hello)),
            };
            let payload = prost::bytes::Bytes::from(envelope.encode_to_vec());
            if let Err(e) = framed.send(payload).await {
                // Fail open: a hello write failure must not kill the audio
                // connection; the peer simply stays on always-on capture.
                warn!("failed to send CaptureHello: {e}; staying always-on");
                capture.state = CaptureLinkStatus::Legacy;
                capture.ack_deadline = None;
            } else {
                info!(
                    "CaptureHello sent (nonce={}), awaiting ack within {ACK_TIMEOUT:?}",
                    capture.nonce
                );
            }
        }

        // 始终请求手机身份：旧手机把未知 oneof 忽略（也从不读这个方向），
        // 新手机回复 ClientHello，用于去重与路径粘性。
        let request = CaptureEnvelope {
            payload: Some(Payload::IdentityRequest(IdentityRequest {})),
        };
        let identity_sent = framed
            .send(prost::bytes::Bytes::from(request.encode_to_vec()))
            .await
            .is_ok();
        if !identity_sent {
            warn!("failed to send IdentityRequest to {addr}; target lock disabled");
        }

        let serial = if addr.ip().is_loopback() {
            self.serial_for_port(lane_port)
        } else {
            None
        };
        let lan_ip = (!addr.ip().is_loopback()).then_some(addr.ip());
        let physically_matched = self
            .target
            .match_peer(TargetPeer {
                client_id: None,
                serial: serial.as_deref(),
                lan_ip,
            })
            .is_target;
        let identity = if self.target.is_empty() || physically_matched || !identity_sent {
            IdentityGate::Resolved
        } else {
            IdentityGate::Pending {
                deadline: Instant::now() + IDENTITY_TIMEOUT,
            }
        };

        let id = self.next_session_id;
        self.next_session_id += 1;
        let connected_at = self.next_connected_at;
        self.next_connected_at += 1;

        info!(
            "session {id} accepted from {addr} on lane {lane_port} \
             (serial={serial:?}, {} session(s) online)",
            self.sessions.len() + 1
        );

        self.sessions.push(Session {
            id,
            framed,
            peer: addr,
            listen_port: lane_port,
            serial,
            hello: None,
            capture,
            identity,
            connected_at,
            capabilities: 0,
            mix_cache: ProcessCache::new(),
        });
        Ok(())
    }

    /// 容量满时找出可以给新连接让位的会话：已判定、非活跃、非目标。
    /// 目标设备不能因为 4 台非目标旧手机在线而一直收到 BUSY。
    fn evictable_standby(&self) -> Option<u64> {
        if self.target.is_empty() {
            return None;
        }
        self.sessions
            .iter()
            .filter(|session| self.active != Some(session.id))
            .filter(|session| !matches!(session.identity, IdentityGate::Pending { .. }))
            .filter(|session| {
                let lan_ip = (!session.peer.ip().is_loopback()).then_some(session.peer.ip());
                !self
                    .target
                    .match_peer(TargetPeer {
                        client_id: session.hello.as_ref().map(|hello| hello.client_id.as_str()),
                        serial: session.serial.as_deref(),
                        lan_ip,
                    })
                    .is_target
            })
            .min_by_key(|session| session.connected_at)
            .map(|session| session.id)
    }

    fn on_frame(&mut self, id: u64, frame: prost::bytes::Bytes) -> Result<(), ConnectError> {
        let Some(position) = self.sessions.iter().position(|session| session.id == id) else {
            return Ok(());
        };

        // 身份帧带魔数前缀，优先于其它解码；避免把音频帧误判成空 ClientHello。
        if frame.len() >= IDENTITY_MAGIC.len() && &frame[..IDENTITY_MAGIC.len()] == IDENTITY_MAGIC {
            match ClientHello::decode(&frame[IDENTITY_MAGIC.len()..]) {
                Ok(hello) => self.apply_client_hello(id, hello),
                Err(e) => warn!("malformed ClientHello from session {id} ignored: {e}"),
            }
            return Ok(());
        }

        // A frame that decodes as a CaptureHelloAck is consumed in every state.
        // A mismatched or late ack must never reach the audio decoder.
        if let Ok(ack) = CaptureHelloAck::decode(&frame[..]) {
            let is_active = self.active == Some(id);
            let session = &mut self.sessions[position];
            match session.capture.state {
                CaptureLinkStatus::Negotiating if ack_matches(&ack, session.capture.nonce) => {
                    info!(
                        "CaptureHelloAck matched on session {id} (nonce={}, capabilities={:#b}), \
                         on-demand linked",
                        ack.nonce, ack.capabilities
                    );
                    session.capture.state = CaptureLinkStatus::Linked;
                    session.capture.ack_deadline = None;
                    // 记录手机能力位；bit1 表示音频包带 seq/采集时间戳。
                    session.capabilities = ack.capabilities;
                    // 下一次 flush 会把当前活跃/备用的目标值发下去。
                    session.capture.last_sent = None;
                    if is_active {
                        self.pending
                            .push_back(StreamerMsg::CaptureLink(CaptureLinkStatus::Linked));
                    }
                }
                CaptureLinkStatus::Negotiating => {
                    warn!(
                        "CaptureHelloAck nonce/version mismatch on session {id} \
                         (got {}, expected {}); legacy, fail-open",
                        ack.nonce, session.capture.nonce
                    );
                    session.capture.state = CaptureLinkStatus::Legacy;
                    session.capture.ack_deadline = None;
                    if is_active {
                        self.pending
                            .push_back(StreamerMsg::CaptureLink(CaptureLinkStatus::Legacy));
                    }
                }
                other => {
                    warn!(
                        "late/stray CaptureHelloAck ignored on session {id} \
                         (state={other:?}, ack nonce={})",
                        ack.nonce
                    );
                }
            }
            return Ok(());
        }

        // 身份未判定前不处理音频；standby 的音频帧直接丢弃。
        if matches!(
            self.sessions[position].identity,
            IdentityGate::Pending { .. }
        ) {
            return Ok(());
        }
        let mix_active = self.mix_active();
        let in_mix = mix_active && self.mixer.has_lane(id);
        if mix_active {
            // 混音模式下只有挂到 lane 的会话出声，其余一律丢弃，避免与主输出双写。
            // 显式勾选但设备离线时 lane 为空，此处同样丢弃所有直写（保持静音）。
            if !in_mix {
                return Ok(());
            }
        } else if self.active != Some(id) {
            return Ok(());
        }

        match AudioPacketMessage::decode(&frame[..]) {
            Ok(packet) => {
                if in_mix {
                    self.push_mixed_packet(position, packet);
                    return Ok(());
                }

                let buffer_size = packet.buffer.len();
                let sample_rate = packet.sample_rate;

                if let Ok(Some(buffer)) = self
                    .stream_config
                    .process_audio_packet(packet, &mut self.process_cache)
                {
                    debug!("received {} bytes", buffer_size);
                    self.pending.push_back(StreamerMsg::UpdateAudioWave {
                        data: AudioPacketMessage::to_wave_data(&buffer, sample_rate),
                    });
                }
                Ok(())
            }
            Err(e) => Err(ConnectError::WriteError(WriteError::Deserializer(e))),
        }
    }

    /// 混音路径：把一路音频处理到输出格式后写入它自己的 lane，并把 `seq` /
    /// `capture_ts_ns` 交给该路的时间线跟踪器。
    fn push_mixed_packet(&mut self, position: usize, packet: AudioPacketMessage) {
        // 解码/降噪之前的到达时刻，避免处理耗时污染时钟跟踪。
        let arrival = Instant::now();
        let params = self.stream_config.audio_params.clone();
        let channels = params.target_format.channel_count.to_number() as usize;
        let session = &mut self.sessions[position];
        let id = session.id;
        let timing = PacketTiming {
            seq: packet.seq,
            capture_ts_ns: packet.capture_ts_ns,
        };

        match process_audio_packet_buffer(&params, packet, &mut session.mix_cache) {
            Ok(buffer) => {
                let interleaved = interleave(&buffer, channels);
                if let Some(lane) = self.mixer.lane_mut(id) {
                    lane.push_timed(&interleaved, timing, arrival);
                }
            }
            Err(e) => warn!("session {id} mixer packet dropped: {e}"),
        }
    }

    /// 记录 `ClientHello`：补齐身份、学习目标绑定、按 `client_id` 去重。
    fn apply_client_hello(&mut self, id: u64, hello: ClientHello) {
        let Some(position) = self.sessions.iter().position(|session| session.id == id) else {
            return;
        };
        let client_id = hello.client_id.clone();
        let peer = TargetPeer {
            client_id: Some(client_id.as_str()),
            serial: self.sessions[position].serial.as_deref(),
            lan_ip: session_lan_ip(&self.sessions[position]),
        };
        let matched = self.target.match_peer(peer);

        // `adb:<serial>` 与手机持久化 ID 的绑定：拔线后从 LAN 连回来仍命中。
        if let Some(serial) = self.sessions[position].serial.clone() {
            self.target.bind_client_id(&serial, &client_id);
        }
        // 已确认是目标的手机换路径（LAN <-> USB）后仍命中。
        if matched.is_target && !self.target.is_empty() {
            self.target.bind_target_client(&client_id);
        }

        info!(
            "ClientHello received on session {id}: id={} name={} transport={}",
            hello.client_id, hello.name, hello.transport_hint
        );
        self.sessions[position].hello = Some(hello);
        self.sessions[position].identity = IdentityGate::Resolved;

        self.dedup_client(id);

        // 活跃会话的身份信息变了，刷新一次 UI。
        if self.active == Some(id)
            && let Some(msg) = self.connected_msg(id)
        {
            self.pending.push_back(msg);
        }
    }

    /// 同一台手机同时从 USB 和 LAN 连进来时只保留一条：优先 USB，其次先到。
    fn dedup_client(&mut self, new_id: u64) {
        let Some(position) = self
            .sessions
            .iter()
            .position(|session| session.id == new_id)
        else {
            return;
        };
        let client_id = match self.sessions[position].hello.as_ref() {
            Some(hello) if !hello.client_id.is_empty() => hello.client_id.clone(),
            _ => return,
        };
        let new_wired = self.sessions[position].peer.ip().is_loopback();
        let new_connected_at = self.sessions[position].connected_at;

        let duplicate = self.sessions.iter().find_map(|session| {
            if session.id == new_id {
                return None;
            }
            let same_client = session
                .hello
                .as_ref()
                .is_some_and(|hello| hello.client_id == client_id);
            if !same_client {
                return None;
            }
            Some(duplicate_to_close(
                session.id,
                session.peer.ip().is_loopback(),
                session.connected_at,
                new_id,
                new_wired,
                new_connected_at,
            ))
        });

        if let Some(duplicate) = duplicate {
            warn!("same phone {client_id} connected twice; closing session {duplicate}");
            self.close_session(duplicate);
        }
    }

    fn status_msg(&self) -> StreamerMsg {
        match self.active.and_then(|id| self.connected_msg(id)) {
            Some(msg) => msg,
            None => StreamerMsg::Listening {
                ip: Some(self.ip),
                port: Some(self.port),
            },
        }
    }

    /// 补上已经到期的混音 tick。
    ///
    /// `wait_event` 每轮只返回一个就绪事件，而帧事件可能持续就绪：按「谁先
    /// 就绪」排队时 `MixTick` 会被一直押后。事件循环每次迭代都先做这一步，
    /// tick 就不再依赖运气。
    fn pump_mix_ticks(&mut self) {
        if !self.mix_mode || self.mixer.is_empty() {
            return;
        }
        let mut ticks = 0;
        while Instant::now() >= self.next_mix && ticks < MAX_MIX_CATCHUP {
            self.advance_mix();
            ticks += 1;
        }
    }

    /// 推进一个混音 tick：混合各路、写主输出缓冲并上报波形。
    fn advance_mix(&mut self) {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.last_mix);
        // tick 迟到说明事件循环被上一次事件阻塞过：这是 30 分钟长跑要抓的信号。
        let late = now.saturating_duration_since(self.next_mix);
        // `elapsed` 也超过阈值才算卡顿：混音刚启用时 `next_mix` 还是旧时刻，
        // 第一次 tick 的 late 很大但 elapsed 接近 0，属于正常启动。
        if late > Duration::from_millis(MIX_TICK_LATE_WARN_MS)
            && elapsed > Duration::from_millis(MIX_TICK_LATE_WARN_MS)
        {
            warn!(
                "mix tick late by {:.1} ms (last interval {:.1} ms)",
                late.as_secs_f64() * 1000.0,
                elapsed.as_secs_f64() * 1000.0
            );
        }
        self.last_mix = now;
        // 固定节拍：按原定时刻推进。若沿用「现在 + 10 ms」，每一次迟到都会把
        // 后续节拍整体后移，事件循环稍有抖动就稳定成 60–80 ms 一拍（#82）。
        self.next_mix += Duration::from_millis(MIX_TICK_MS);
        let elapsed = if now.saturating_duration_since(self.next_mix)
            > Duration::from_millis(MIX_TICK_RESYNC_MS)
        {
            // 落后太多（刚启用混音、或长时间停摆）：重新对齐，不要一次补一大段，
            // 否则会把刚攒起来的 lane 缓冲一把抽干。
            self.next_mix = now + Duration::from_millis(MIX_TICK_MS);
            Duration::ZERO
        } else {
            elapsed
        };

        if self.mixer.is_empty() {
            return;
        }

        let sample_rate = self
            .stream_config
            .audio_params
            .target_format
            .sample_rate
            .to_number() as usize;

        // 按实际流逝时间生成帧数：定时器抖动时一次多写几帧，避免输出速率
        // 低于实时导致 lane 持续丢帧。上限 50 ms，与 playout 的 max excess 对齐。
        let frames = ((elapsed.as_secs_f64() * sample_rate as f64).round() as usize)
            .clamp(1, (sample_rate * 50 / 1000).max(1));

        let mixed = self.mixer.mix_frames(frames).to_vec();
        // `ANDROIDMIC_MUTE_MONITOR=1` 时只把 dump 落盘，不把混音送到扬声器：
        // 长跑测量不需要本地监听，静音可以避免外放噪声，也排除输出端点抖动。
        let written = if monitor_muted() {
            let silence = vec![0.0f32; mixed.len()];
            self.stream_config.write_mixed(&silence)
        } else {
            self.stream_config.write_mixed(&mixed)
        };

        // 每 30 秒（约 3000 个 tick）记录一次混音状态，便于现场诊断。
        static MIX_TICKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let ticks = MIX_TICKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if ticks % 3000 == 0 {
            let peak = mixed
                .iter()
                .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
            let ids: Vec<u64> = self.mixer.lane_ids().collect();
            let lanes: Vec<String> = ids
                .into_iter()
                .filter_map(|id| {
                    let lane = self.mixer.lane_mut(id)?;
                    Some(format!(
                        "{id}: buf={:.1}ms drift={:+.0}ppm step={:+.0}ppm drop={} under={} gap={}",
                        lane.buffered_ms(),
                        lane.drift_ppm(),
                        lane.step_ppm(),
                        lane.dropped_frames(),
                        lane.underrun_frames(),
                        lane.gap_filled_frames()
                    ))
                })
                .collect();
            info!(
                "mixer: {} lane(s), peak {peak:.4}, limiter hits {}, [{}]",
                lanes.len(),
                self.mixer.limiter_hits,
                lanes.join(", ")
            );
        }

        if self.stream_config.is_window_visible && written > 0 && !mixed.is_empty() {
            let channels = self
                .stream_config
                .audio_params
                .target_format
                .channel_count
                .to_number() as usize;
            let mono: Vec<f32> = if channels <= 1 {
                mixed.clone()
            } else {
                mixed
                    .chunks(channels)
                    .map(|frame| frame.iter().sum::<f32>() / channels as f32)
                    .collect()
            };
            self.pending.push_back(StreamerMsg::UpdateAudioWave {
                data: AudioPacketMessage::to_wave_data(&mono, sample_rate as u32),
            });
        }

        // 电平按固定节奏上报，取区间峰值而不是瞬时值，UI 不会闪烁。
        if now >= self.next_level_report {
            self.next_level_report = now + Duration::from_millis(MIX_LEVEL_INTERVAL_MS);
            self.report_mix_levels();
        }
    }
}

/// 一次 `next()` 里任一就绪的事件。
enum Event {
    Accept(usize, io::Result<(TcpStream, SocketAddr)>),
    Handshake(Option<HandshakeDone>),
    Frame(u64, Option<io::Result<prost::bytes::Bytes>>),
    Deadline,
    MixTick,
}

impl Event {
    /// 诊断日志里的事件名；不打印 payload，避免每个事件都格式化大缓冲。
    fn label(&self) -> &'static str {
        match self {
            Event::Accept(..) => "accept",
            Event::Handshake(..) => "handshake",
            Event::Frame(..) => "frame",
            Event::Deadline => "deadline",
            Event::MixTick => "mix_tick",
        }
    }
}

/// 参与活跃选择的一条会话。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveCandidate {
    id: u64,
    connected_at: u64,
    /// 身份已判定（`ClientHello`、物理命中或闸门超时）。
    resolved: bool,
    /// 命中的目标候选下标；`None` 表示不是目标。
    target_rank: Option<usize>,
    /// 手机持久化身份；旧手机（没有 `ClientHello`）为 `None`。
    client_id: Option<String>,
}

/// 单活跃选择（纯函数）：
/// 1. 未配置目标：先到先得；
/// 2. 有目标：命中的最高优先级（`rank` 最小），同优先级先到先得；
/// 3. 目标都不在线：`fallback_any` 时先到先得，否则保持静音（`None`）。
fn pick_active(target: &ConnectionTargetConfig, candidates: &[ActiveCandidate]) -> Option<u64> {
    let resolved = || candidates.iter().filter(|candidate| candidate.resolved);

    if target.is_empty() {
        return resolved()
            .min_by_key(|candidate| candidate.connected_at)
            .map(|candidate| candidate.id);
    }

    let best_target = resolved()
        .filter(|candidate| candidate.target_rank.is_some())
        .min_by_key(|candidate| {
            (
                candidate.target_rank.unwrap_or(usize::MAX),
                candidate.connected_at,
            )
        });
    if let Some(candidate) = best_target {
        return Some(candidate.id);
    }

    if target.fallback_any {
        return resolved()
            .min_by_key(|candidate| candidate.connected_at)
            .map(|candidate| candidate.id);
    }
    None
}

/// 混音 lane 选择（纯函数）：
/// - `selected` 非空：严格按用户勾选顺序；选中的设备不在线时该路缺席，不自动
///   混入其他手机；
/// - `selected` 为空：与单活跃选主一致的目标优先级，最多 `MIX_MAX_LANES` 路；
///   目标都不在线且 `fallback_any = false` 时返回空，避免把陌生手机混进来。
fn select_mix_lane_ids(
    target: &ConnectionTargetConfig,
    selected: &[String],
    candidates: &[ActiveCandidate],
) -> Vec<u64> {
    if !selected.is_empty() {
        let mut ids: Vec<u64> = Vec::new();
        for client_id in selected {
            if ids.len() >= MIX_MAX_LANES {
                break;
            }
            let Some(candidate) = candidates
                .iter()
                .find(|candidate| candidate.client_id.as_deref() == Some(client_id.as_str()))
            else {
                continue;
            };
            // 重复勾选同一台设备时只占一个 lane。
            if !ids.contains(&candidate.id) {
                ids.push(candidate.id);
            }
        }
        return ids;
    }

    let ordered_by_arrival = || {
        let mut ordered = candidates.to_vec();
        ordered.sort_unstable_by_key(|candidate| candidate.connected_at);
        ordered
    };

    if target.is_empty() {
        return ordered_by_arrival()
            .into_iter()
            .take(MIX_MAX_LANES)
            .map(|candidate| candidate.id)
            .collect();
    }

    let mut matched: Vec<(usize, u64, u64)> = candidates
        .iter()
        .filter_map(|candidate| {
            candidate
                .target_rank
                .map(|rank| (rank, candidate.connected_at, candidate.id))
        })
        .collect();
    if !matched.is_empty() {
        matched.sort_unstable();
        return matched
            .into_iter()
            .take(MIX_MAX_LANES)
            .map(|(_, _, id)| id)
            .collect();
    }

    if target.fallback_any {
        ordered_by_arrival()
            .into_iter()
            .take(MIX_MAX_LANES)
            .map(|candidate| candidate.id)
            .collect()
    } else {
        Vec::new()
    }
}

/// 同一 `client_id` 的两条会话要关掉哪一条：优先保留 USB，其次先连接的。
fn duplicate_to_close(
    existing_id: u64,
    existing_wired: bool,
    existing_connected_at: u64,
    new_id: u64,
    new_wired: bool,
    new_connected_at: u64,
) -> u64 {
    match (existing_wired, new_wired) {
        (false, true) => existing_id,
        (true, false) => new_id,
        _ => {
            if existing_connected_at <= new_connected_at {
                new_id
            } else {
                existing_id
            }
        }
    }
}

fn session_lan_ip(session: &Session) -> Option<IpAddr> {
    (!session.peer.ip().is_loopback()).then_some(session.peer.ip())
}

/// CHECK 握手，带超时，避免慢连接阻塞其它会话。
async fn handshake(stream: &mut TcpStream, addr: SocketAddr) -> bool {
    let exchange = async {
        let mut buf = [0u8; CHECK_1.len()];
        stream.read_exact(&mut buf).await?;
        if buf != CHECK_1.as_bytes() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "handshake magic mismatch: {} != {}",
                    CHECK_1,
                    String::from_utf8_lossy(&buf)
                ),
            ));
        }
        stream.write_all(CHECK_2.as_bytes()).await
    };

    match tokio::time::timeout(MAX_WAIT_TIME, exchange).await {
        Ok(Ok(())) => {
            info!("connection accepted, remote address: {addr}");
            true
        }
        Ok(Err(e)) => {
            warn!("handshake failed from {addr}: {e}; continuing to listen");
            false
        }
        Err(_) => {
            warn!("handshake timed out after {MAX_WAIT_TIME:?} from {addr}; dropping it");
            false
        }
    }
}

/// Bind a listening socket with `SO_REUSEADDR` set, so a quick rebind after a
/// dropped connection does not fail while the previous socket is in `TIME_WAIT`.
async fn bind_reusable(ip: IpAddr, port: u16) -> Result<TcpListener, ConnectError> {
    let socket = match ip {
        IpAddr::V4(_) => TcpSocket::new_v4(),
        IpAddr::V6(_) => TcpSocket::new_v6(),
    }
    .map_err(|e| ConnectError::CantBindPort(port, e))?;

    socket
        .set_reuseaddr(true)
        .map_err(|e| ConnectError::CantBindPort(port, e))?;
    socket
        .bind(SocketAddr::from((ip, port)))
        .map_err(|e| ConnectError::CantBindPort(port, e))?;
    socket
        .listen(128)
        .map_err(|e| ConnectError::CantBindPort(port, e))
}

impl StreamerTrait for TcpStreamer {
    fn reconfigure_stream(&mut self, stream_config: AudioStream) {
        self.stream_config = stream_config;
        self.process_cache.clear();

        // 混音设备选择与每路音量随配置一起刷新（重连/改采样率都会走到这里）。
        self.mix_clients = self.stream_config.audio_params.mix_clients.clone();
        self.mix_gains = self.stream_config.audio_params.mix_gains.clone();
        self.mix_mutes = self.stream_config.audio_params.mix_mutes.clone();

        // 采样率/声道或混音开关变化时重建混音器，旧 lane 的缓冲不再适用。
        let mix_mode = self.stream_config.audio_params.mix_mode;
        let channels = self
            .stream_config
            .audio_params
            .target_format
            .channel_count
            .to_number() as usize;
        let rate = self
            .stream_config
            .audio_params
            .target_format
            .sample_rate
            .to_number() as usize;
        let tick_frames = (rate * MIX_TICK_MS as usize / 1000).max(1);
        if mix_mode != self.mix_mode
            || self.mixer.channels() != channels
            || self.mixer.tick_frames() != tick_frames
        {
            self.mix_mode = mix_mode;
            let mut mixer = Mixer::new(channels, rate);
            if mix_mode {
                if let Some(dump) = MixDump::from_env(rate, channels, mixer.tick_frames()) {
                    info!("mix dump enabled: {}", dump.dir().display());
                    mixer.enable_dump(dump);
                }
            }
            self.mixer = mixer;
        }
        self.refresh_mix_lanes();
    }

    fn set_capture_demand(&mut self, enabled: bool) {
        self.demand = enabled;
    }

    fn set_capture_degraded(&mut self, degraded: bool) {
        self.degraded = degraded;
    }

    fn set_mix_settings(
        &mut self,
        clients: Vec<String>,
        gains: std::collections::HashMap<String, f32>,
        mutes: Vec<String>,
    ) {
        self.mix_clients = clients;
        self.mix_gains = gains;
        self.mix_mutes = mutes;
        // 只重算 lane 与增益，不碰音频输出流。
        self.refresh_mix_lanes();
    }

    fn set_window_visible(&mut self, visible: bool) {
        if self.stream_config.is_window_visible != visible {
            info!("window visibility changed: {visible}");
            self.stream_config.is_window_visible = visible;
        }
    }

    fn status(&self) -> StreamerMsg {
        self.status_msg()
    }

    async fn next(&mut self) -> Result<Option<StreamerMsg>, ConnectError> {
        loop {
            // 先补到期的混音 tick，再去取消息或等事件：无论帧事件多密集，
            // 混音节拍都不会被事件循环饿住。
            self.pump_mix_ticks();

            if let Some(msg) = self.pending.pop_front() {
                return Ok(Some(msg));
            }

            self.tick().await?;
            if let Some(msg) = self.pending.pop_front() {
                return Ok(Some(msg));
            }

            let Some(event) = self.wait_event().await else {
                // 没有任何 listener / 会话 / deadline 可等：避免忙等。
                tokio::time::sleep(Duration::from_millis(100)).await;
                return Ok(None);
            };
            // 事件循环是单线程的：任何一次处理卡住都会让混音 tick 迟到。
            let label = event.label();
            let started = Instant::now();
            let result = self.handle_event(event).await;
            let spent = started.elapsed();
            if spent > Duration::from_millis(EVENT_SLOW_WARN_MS) {
                warn!("event {label} took {:.1} ms", spent.as_secs_f64() * 1000.0);
            }
            result?;
        }
    }
}

/// Generate a fresh handshake nonce. `rand` is a dev-dependency only, so seed
/// from the wall clock; the nonce only needs to be unique per connection.
fn new_nonce() -> u32 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    elapsed.as_secs() as u32 ^ elapsed.subsec_nanos()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(
        id: u64,
        connected_at: u64,
        resolved: bool,
        rank: Option<usize>,
    ) -> ActiveCandidate {
        ActiveCandidate {
            id,
            connected_at,
            resolved,
            target_rank: rank,
            client_id: None,
        }
    }

    fn candidate_with_client(id: u64, connected_at: u64, client_id: &str) -> ActiveCandidate {
        ActiveCandidate {
            id,
            connected_at,
            resolved: true,
            target_rank: None,
            client_id: Some(client_id.to_string()),
        }
    }

    fn target(ranked: bool) -> ConnectionTargetConfig {
        if ranked {
            ConnectionTargetConfig {
                preferred: vec!["adb:9e779dea".into()],
                fallback_any: false,
                ..Default::default()
            }
        } else {
            ConnectionTargetConfig::default()
        }
    }

    #[test]
    fn mix_lanes_use_arrival_order_without_targets() {
        let candidates = vec![
            candidate(3, 30, true, None),
            candidate(1, 10, true, None),
            candidate(2, 20, true, None),
        ];

        assert_eq!(
            select_mix_lane_ids(&ConnectionTargetConfig::default(), &[], &candidates),
            vec![1, 2]
        );
    }

    #[test]
    fn mix_lanes_prefer_targets_even_if_later() {
        let candidates = vec![
            candidate(1, 10, true, None),
            candidate(2, 20, true, None),
            candidate(9, 90, true, Some(0)),
        ];
        let config = ConnectionTargetConfig {
            preferred: vec!["adb:9e779dea".into()],
            fallback_any: false,
            ..Default::default()
        };

        assert_eq!(select_mix_lane_ids(&config, &[], &candidates), vec![9]);
    }

    #[test]
    fn mix_lanes_stay_silent_when_targets_offline() {
        let candidates = vec![candidate(1, 10, true, None)];
        let config = ConnectionTargetConfig {
            preferred: vec!["adb:9e779dea".into()],
            fallback_any: false,
            ..Default::default()
        };

        assert!(select_mix_lane_ids(&config, &[], &candidates).is_empty());
        // fallback_any 打开后回到先到先得。
        let fallback = ConnectionTargetConfig {
            fallback_any: true,
            ..config
        };
        assert_eq!(select_mix_lane_ids(&fallback, &[], &candidates), vec![1]);
    }

    #[test]
    fn mix_lanes_follow_explicit_selection_order() {
        let candidates = vec![
            candidate_with_client(1, 10, "phone-a"),
            candidate_with_client(2, 20, "phone-b"),
            candidate_with_client(3, 30, "phone-c"),
        ];
        let selected = vec!["phone-c".to_string(), "phone-a".to_string()];

        // 勾选顺序优先于连接先后；未被勾选的 phone-b 不参与。
        assert_eq!(
            select_mix_lane_ids(&ConnectionTargetConfig::default(), &selected, &candidates),
            vec![3, 1]
        );
    }

    #[test]
    fn explicit_selection_does_not_fall_back_when_offline() {
        let candidates = vec![candidate_with_client(1, 10, "phone-a")];
        let selected = vec!["phone-gone".to_string()];

        // 用户明确指定的设备不在线：该路静音，不能混入其他手机。
        assert!(
            select_mix_lane_ids(&ConnectionTargetConfig::default(), &selected, &candidates)
                .is_empty()
        );
    }

    #[test]
    fn explicit_selection_handles_legacy_phones_without_client_id() {
        let candidates = vec![
            candidate(1, 10, true, None),
            candidate_with_client(2, 20, "phone-b"),
        ];
        let selected = vec!["phone-b".to_string()];

        // 旧手机没有 client_id，无法被勾选。
        assert_eq!(
            select_mix_lane_ids(&ConnectionTargetConfig::default(), &selected, &candidates),
            vec![2]
        );
    }

    #[test]
    fn explicit_selection_dedupes_and_caps_lanes() {
        let candidates = vec![
            candidate_with_client(1, 10, "phone-a"),
            candidate_with_client(2, 20, "phone-b"),
            candidate_with_client(3, 30, "phone-c"),
        ];
        let selected = vec![
            "phone-a".to_string(),
            "phone-a".to_string(),
            "phone-b".to_string(),
            "phone-c".to_string(),
        ];

        // 重复项只占一个 lane，超过上限的勾选被截断。
        assert_eq!(
            select_mix_lane_ids(&ConnectionTargetConfig::default(), &selected, &candidates),
            vec![1, 2]
        );
    }

    #[test]
    fn ack_timeout_is_800ms() {
        // The PC waits 800ms for a matching ack; anything slower is treated as
        // a legacy peer and fails open to always-on capture.
        assert_eq!(ACK_TIMEOUT, Duration::from_millis(800));
    }

    #[test]
    fn ack_matches_version_and_nonce() {
        let ack = CaptureHelloAck {
            protocol_version: CAPTURE_PROTOCOL_VERSION,
            capabilities: CAPABILITIES_ON_DEMAND,
            nonce: 42,
        };

        assert!(ack_matches(&ack, 42));
        // Wrong nonce: a stale/echoed ack must not link the channel.
        assert!(!ack_matches(&ack, 43));

        let wrong_version = CaptureHelloAck {
            protocol_version: 9,
            capabilities: CAPABILITIES_ON_DEMAND,
            nonce: 42,
        };
        assert!(!ack_matches(&wrong_version, 42));
    }

    #[test]
    fn ack_deadline_is_absolute_and_not_refreshed_by_incoming_frames() {
        let mut channel = CaptureChannel::new(true);
        let now = Instant::now();
        channel.state = CaptureLinkStatus::Negotiating;
        channel.ack_deadline = Some(now + ACK_TIMEOUT);

        assert!(!channel.ack_deadline_elapsed(now));
        assert!(!channel.ack_deadline_elapsed(now + ACK_TIMEOUT / 2));
        assert!(channel.ack_deadline_elapsed(now + ACK_TIMEOUT));
        assert!(channel.ack_deadline_elapsed(now + ACK_TIMEOUT + Duration::from_millis(1)));
    }

    #[test]
    fn ack_timeout_falls_back_to_legacy_fail_open() {
        let mut channel = CaptureChannel::new(true);
        channel.state = CaptureLinkStatus::Negotiating;
        channel.ack_deadline = Some(Instant::now() + ACK_TIMEOUT);

        channel.ack_timed_out();

        assert_eq!(channel.state, CaptureLinkStatus::Legacy);
        assert!(channel.ack_deadline.is_none());
        assert!(!channel.ack_deadline_elapsed(Instant::now() + ACK_TIMEOUT));
    }

    #[test]
    fn disabled_channel_never_negotiates() {
        let channel = CaptureChannel::new(false);
        assert_eq!(channel.state, CaptureLinkStatus::Inactive);
        assert!(channel.last_sent.is_none());
    }

    #[test]
    fn identity_magic_prefixes_a_capture_reject() {
        let reject = CaptureReject {
            reason: RejectReason::Busy as i32,
        };
        let mut payload = Vec::from(*IDENTITY_MAGIC);
        payload.extend(reject.encode_to_vec());

        assert_eq!(&payload[..4], IDENTITY_MAGIC);
        // 魔数后的 body 必须直接解码成 CaptureReject；不能再套一层
        // CaptureEnvelope，否则手机端只会读到默认 reason=0。
        let decoded = CaptureReject::decode(&payload[4..]).unwrap();
        assert_eq!(decoded.reason, RejectReason::Busy as i32);
    }

    #[test]
    fn no_target_picks_the_earliest_resolved_session() {
        let config = target(false);
        let candidates = [
            candidate(2, 20, true, None),
            candidate(1, 10, true, None),
            candidate(3, 5, false, None),
        ];

        assert_eq!(pick_active(&config, &candidates), Some(1));
    }

    #[test]
    fn target_outranks_an_earlier_fallback_session() {
        let config = ConnectionTargetConfig {
            preferred: vec!["adb:9e779dea".into()],
            fallback_any: true,
            ..Default::default()
        };
        let candidates = [
            candidate(1, 10, true, None),
            candidate(2, 20, true, Some(0)),
        ];

        assert_eq!(pick_active(&config, &candidates), Some(2));
    }

    #[test]
    fn lower_rank_wins_between_targets() {
        let config = ConnectionTargetConfig {
            preferred: vec!["lan:192.168.3.19".into(), "id:phone-a".into()],
            fallback_any: false,
            ..Default::default()
        };
        let candidates = [
            candidate(1, 10, true, Some(1)),
            candidate(2, 20, true, Some(0)),
        ];

        assert_eq!(pick_active(&config, &candidates), Some(2));
    }

    #[test]
    fn same_rank_prefers_the_earlier_session() {
        let config = ConnectionTargetConfig {
            preferred: vec!["id:phone-a".into()],
            fallback_any: true,
            ..Default::default()
        };
        let candidates = [
            candidate(1, 30, true, Some(0)),
            candidate(2, 20, true, Some(0)),
        ];

        assert_eq!(pick_active(&config, &candidates), Some(2));
    }

    #[test]
    fn strict_target_without_its_phone_stays_silent() {
        let config = target(true);
        let candidates = [candidate(1, 10, true, None)];

        assert_eq!(pick_active(&config, &candidates), None);
    }

    #[test]
    fn fallback_target_without_its_phone_uses_the_earliest() {
        let config = ConnectionTargetConfig {
            preferred: vec!["adb:9e779dea".into()],
            fallback_any: true,
            ..Default::default()
        };
        let candidates = [candidate(2, 20, true, None), candidate(1, 10, true, None)];

        assert_eq!(pick_active(&config, &candidates), Some(1));
    }

    #[test]
    fn unresolved_sessions_never_become_active() {
        let config = target(false);
        let candidates = [candidate(1, 10, false, None)];

        assert_eq!(pick_active(&config, &candidates), None);
    }

    #[test]
    fn reverse_port_map_keeps_assignments_stable() {
        let mut map = ReversePortMap::new(54345, 4);

        assert_eq!(
            map.assign(&["a".into(), "b".into()]),
            vec![("a".into(), 54345), ("b".into(), 54346)]
        );
        // 新设备加进来时，旧设备端口不变。
        assert_eq!(
            map.assign(&["b".into(), "a".into(), "c".into()]),
            vec![
                ("b".into(), 54346),
                ("a".into(), 54345),
                ("c".into(), 54347)
            ]
        );
        assert_eq!(map.port_for("a"), Some(54345));
        assert_eq!(map.serial_for_port(54346).as_deref(), Some("b"));
    }

    #[test]
    fn reverse_port_map_recycles_a_departed_device() {
        let mut map = ReversePortMap::new(54345, 2);
        map.assign(&["a".into(), "b".into()]);

        // a 离线：端口回收给新设备 c。
        assert_eq!(
            map.assign(&["b".into(), "c".into()]),
            vec![("b".into(), 54346), ("c".into(), 54345)]
        );
        assert_eq!(map.port_for("a"), None);
    }

    #[test]
    fn reverse_port_map_skips_devices_beyond_the_lane_count() {
        let mut map = ReversePortMap::new(54345, 2);

        assert_eq!(
            map.assign(&["a".into(), "b".into(), "c".into()]),
            vec![("a".into(), 54345), ("b".into(), 54346)]
        );
        assert_eq!(map.port_for("c"), None);
    }

    #[test]
    fn reverse_port_map_handles_port_overflow() {
        let mut map = ReversePortMap::new(u16::MAX - 1, 4);
        assert_eq!(map.lane_ports(), vec![u16::MAX - 1, u16::MAX]);

        assert_eq!(
            map.assign(&["a".into(), "b".into(), "c".into()]),
            vec![("a".into(), u16::MAX - 1), ("b".into(), u16::MAX)]
        );
    }

    #[test]
    fn duplicate_keeps_the_wired_session() {
        // 已有的 LAN 会话 vs 新的 USB 会话：保留 USB。
        assert_eq!(duplicate_to_close(1, false, 10, 2, true, 20), 1);
        // 已有的 USB 会话 vs 新的 LAN 会话：保留 USB。
        assert_eq!(duplicate_to_close(1, true, 10, 2, false, 20), 2);
        // 同为 USB / 同为 LAN：保留先连接的。
        assert_eq!(duplicate_to_close(1, true, 10, 2, true, 20), 2);
        assert_eq!(duplicate_to_close(1, true, 20, 2, true, 10), 1);
    }
}
