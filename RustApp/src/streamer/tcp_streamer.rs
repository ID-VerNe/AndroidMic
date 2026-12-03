use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use futures::{SinkExt, StreamExt};
use prost::Message;
use socket2::{SockRef, TcpKeepalive};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
};
use tokio_util::codec::{Framed, LengthDelimitedCodec};

use crate::{
    audio::process::ProcessCache,
    config::{ConnectionMode, ConnectionTargetConfig, TargetPeer, TcpKeepaliveConfig},
    streamer::{
        CHECK_1, CHECK_2, CaptureLinkStatus, ClientInfo, StreamerMsg, WriteError,
        message::{
            CaptureControl, CaptureEnvelope, CaptureHello, CaptureHelloAck, CaptureReject,
            ClientHello, IdentityRequest, RejectReason, capture_envelope::Payload,
        },
    },
};

use super::{AudioPacketMessage, AudioStream, ConnectError, StreamerTrait, TransportPath};

const MAX_WAIT_TIME: Duration = Duration::from_millis(1500);

/// On-demand capture protocol version spoken by this PC build.
const CAPTURE_PROTOCOL_VERSION: u32 = 1;
/// Capability bit0: on-demand capture.
const CAPTURE_CAPABILITIES_ON_DEMAND: u32 = 1;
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
/// 匹配；旧手机没有身份帧，也必须在一个可预期的时间内放行或拒绝。
const IDENTITY_TIMEOUT: Duration = Duration::from_millis(800);
const DISCONNECT_LOOP_DETECTER_MAX: u32 = 1000;

/// delay before the first rebind after a dropped connection
const REBIND_INITIAL_DELAY: Duration = Duration::from_millis(500);
/// maximum delay between two rebind attempts
const REBIND_MAX_DELAY: Duration = Duration::from_secs(5);
/// backoff multiplier applied after each failed rebind attempt
const REBIND_BACKOFF_FACTOR: u32 = 2;
/// number of retries after the first failed bind before surfacing the bind error
const REBIND_MAX_RETRIES: u32 = 6;

pub struct TcpStreamer {
    ip: IpAddr,
    pub port: u16,
    pub state: TcpStreamerState,
    /// Peer of the current (or last) accepted connection. `None` while
    /// listening, so a status read cannot report a stale remote address.
    peer: Option<SocketAddr>,
    stream_config: AudioStream,
    process_cache: ProcessCache,
    keepalive: TcpKeepaliveConfig,
    capture: CaptureChannel,
    /// 目标手机锁定配置；`preferred` 为空表示不启用身份闸门。
    target: ConnectionTargetConfig,
    /// 当前 loopback 连接对应的 adb serial。只有唯一 tunnel 时才由
    /// Auto/Adb streamer 写入；多设备共享同一端口时保持 `None`，此时只能
    /// 依赖 `ClientHello.client_id` 或 LAN IP 匹配。
    tunnel_serial: Arc<Mutex<Option<String>>>,
    /// 当前连接的身份判定状态。
    identity: IdentityGate,
    /// 当前连接收到的 ClientHello；判定完成后仍保留，用于 UI 展示。
    client_hello: Option<ClientHello>,
    /// 已向 App 上报过 Connected 的当前连接。
    announced: bool,
}

/// 当前连接的身份判定状态。
#[derive(Debug, Clone)]
enum IdentityGate {
    /// 未配置目标：不做等待，立即按旧行为放行。
    NotRequired,
    /// 已请求身份，等待 `ClientHello` 或超时。
    Pending { deadline: Instant },
    /// 已做出接受决定。
    Resolved,
}

/// On-demand capture negotiation/control state carried on the TCP (or ADB-over
/// TCP) connection. UDP/USB transports never own one: the control channel
/// exists only here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CaptureChannel {
    enabled: bool,
    state: CaptureLinkStatus,
    nonce: u32,
    ack_deadline: Option<Instant>,
    /// Latest debounced demand from the PC watcher.
    demand: bool,
    /// Demand changed while linked and still needs to be flushed to the peer.
    demand_dirty: bool,
    /// The local probe source is unavailable: fail open by forcing capture on.
    /// While degraded, a `false` demand can never pull the phone back to muted.
    degraded: bool,
}

impl CaptureChannel {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            state: CaptureLinkStatus::Inactive,
            nonce: 0,
            ack_deadline: None,
            demand: false,
            demand_dirty: false,
            degraded: false,
        }
    }

    /// Record a debounced demand change. Only a linked channel marks the demand
    /// dirty so it can be flushed; before the ack arrives or on a legacy peer
    /// the demand is cached but never sent (fail-open). While degraded the
    /// forced-on state wins: a `false` demand cannot mute the phone.
    fn set_demand(&mut self, enabled: bool) {
        if self.degraded && !enabled {
            return;
        }
        let changed = self.demand != enabled;
        self.demand = enabled;

        if changed && self.state == CaptureLinkStatus::Linked {
            self.demand_dirty = true;
        }
    }

    /// Mark the local probe source degraded (or recover from it). Degradation
    /// forces capture on end-to-end: the Hello advertises `capture_enabled=true`
    /// and, once linked, a `Control(true)` is flushed.
    fn set_degraded(&mut self, degraded: bool) {
        self.degraded = degraded;
        if degraded {
            let changed = !self.demand;
            self.demand = true;
            if changed && self.state == CaptureLinkStatus::Linked {
                self.demand_dirty = true;
            }
        }
    }

    /// Demand advertised on the Hello and flushed on Control: degraded fails
    /// open to always-on.
    fn effective_demand(&self) -> bool {
        self.degraded || self.demand
    }

    /// Ack did not arrive within the timeout: treat the peer as legacy and stay
    /// always-on. The cached demand is kept, but no control frame is sent.
    fn ack_timed_out(&mut self) {
        self.state = CaptureLinkStatus::Legacy;
        self.ack_deadline = None;
    }

    /// Whether the absolute ack deadline recorded when the Hello was sent has
    /// elapsed. The deadline is measured from the Hello, not from the last
    /// received frame: continuous audio packets must not push it back.
    fn ack_deadline_elapsed(&self, now: Instant) -> bool {
        match self.ack_deadline {
            Some(deadline) => now >= deadline,
            None => false,
        }
    }
}

/// Whether an ack matches the negotiated protocol version and nonce. A mismatch
/// means the peer is legacy; the read loop falls back to always-on.
fn ack_matches(ack: &CaptureHelloAck, nonce: u32) -> bool {
    ack.protocol_version == CAPTURE_PROTOCOL_VERSION && ack.nonce == nonce
}

#[allow(clippy::large_enum_variant)]
pub enum TcpStreamerState {
    Listening {
        listener: TcpListener,
    },
    Streaming {
        framed: Framed<TcpStream, LengthDelimitedCodec>,
        disconnect_loop_detecter: u32,
    },
}

pub async fn new(
    ip: IpAddr,
    port: u16,
    stream_config: AudioStream,
    keepalive: TcpKeepaliveConfig,
    on_demand_enabled: bool,
    target: ConnectionTargetConfig,
    tunnel_serial: Arc<Mutex<Option<String>>>,
) -> Result<TcpStreamer, ConnectError> {
    let listener = bind_reusable(ip, port).await?;

    let addr = TcpListener::local_addr(&listener).map_err(ConnectError::NoLocalAddress)?;

    info!("TCP server listening on {addr}");

    info!(
        "tcp keepalive configured: time={}s interval={}s retries={}",
        keepalive.time_duration().as_secs(),
        keepalive.interval_duration().as_secs(),
        keepalive.retry_count()
    );

    let streamer = TcpStreamer {
        ip,
        port: addr.port(),
        stream_config,
        state: TcpStreamerState::Listening { listener },
        peer: None,
        process_cache: ProcessCache::new(),
        keepalive,
        capture: CaptureChannel::new(on_demand_enabled),
        target,
        tunnel_serial,
        identity: IdentityGate::NotRequired,
        client_hello: None,
        announced: false,
    };

    Ok(streamer)
}

impl TcpStreamer {
    /// Peer address of the live connection, when one is accepted.
    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer
    }

    /// Whether the live connection arrived over the LAN. A loopback peer can
    /// only be the `adb reverse` tunnel, so a non-loopback peer means the phone
    /// dialled the Wi-Fi address and holds a socket this machine cannot move to
    /// the cable.
    pub fn streaming_over_lan(&self) -> bool {
        matches!(self.state, TcpStreamerState::Streaming { .. })
            && self.peer.is_some_and(|peer| !peer.ip().is_loopback())
    }

    /// Close the live connection and go back to listening.
    ///
    /// Nothing is sent to the phone: it sees the same FIN it gets when the
    /// cable is pulled, and its own reconnect walk re-dials the candidates in
    /// order. In `Auto` that walk starts at loopback, so a peer that dropped a
    /// LAN socket reconnects through the tunnel when one is up.
    pub(crate) async fn drop_connection(&mut self) -> Result<Option<StreamerMsg>, ConnectError> {
        if !matches!(self.state, TcpStreamerState::Streaming { .. }) {
            return Ok(None);
        }

        self.relisten().await
    }

    /// Message describing the live connection, with the transport derived from
    /// the actual peer: a loopback accept can only have arrived through the
    /// `adb reverse` tunnel.
    fn connected_msg(&self, mode: ConnectionMode) -> StreamerMsg {
        StreamerMsg::Connected {
            ip: Some(self.ip),
            port: Some(self.port),
            mode,
            path: self.peer.map(|peer| {
                if peer.ip().is_loopback() {
                    TransportPath::Wired
                } else {
                    TransportPath::Lan(peer.ip())
                }
            }),
            client: self.client_info(),
        }
    }

    /// 当前连接的身份信息。旧手机没有 `ClientHello` 时也合成一条，UI 至少能
    /// 显示 IP / USB；`is_target` 用物理来源的匹配结果填充。
    fn client_info(&self) -> Option<ClientInfo> {
        let peer = self.peer?;
        let serial = if peer.ip().is_loopback() {
            self.tunnel_serial
                .lock()
                .ok()
                .and_then(|serial| serial.clone())
        } else {
            None
        };
        let lan_ip = (!peer.ip().is_loopback()).then_some(peer.ip());
        let hello = self.client_hello.clone();
        let matched = self.target.match_peer(TargetPeer {
            client_id: hello.as_ref().map(|hello| hello.client_id.as_str()),
            serial: serial.as_deref(),
            lan_ip,
        });

        Some(ClientInfo {
            client_id: hello
                .as_ref()
                .map(|hello| hello.client_id.clone())
                .unwrap_or_default(),
            name: hello
                .as_ref()
                .map(|hello| hello.name.clone())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| match (&serial, lan_ip) {
                    (_, Some(ip)) => ip.to_string(),
                    (Some(serial), None) => format!("USB {serial}"),
                    (None, None) => "Unknown phone".to_string(),
                }),
            model: hello
                .as_ref()
                .map(|hello| hello.model.clone())
                .unwrap_or_default(),
            transport_hint: hello
                .as_ref()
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
        })
    }

    /// 当前连接是否已通过身份闸门（或无需闸门）。
    fn identity_ready(&self) -> bool {
        !matches!(self.identity, IdentityGate::Pending { .. })
    }

    /// 按当前状态判定接受还是拒绝。返回 `None` 表示继续等待。
    fn resolve_identity(&mut self) -> Option<IdentityDecision> {
        let IdentityGate::Pending { deadline } = &self.identity else {
            return Some(IdentityDecision::Accept);
        };

        let peer = self.peer?;
        let hello = self.client_hello.as_ref();
        let serial = if peer.ip().is_loopback() {
            self.tunnel_serial
                .lock()
                .ok()
                .and_then(|serial| serial.clone())
        } else {
            None
        };
        let lan_ip = (!peer.ip().is_loopback()).then_some(peer.ip());
        identity_decision(
            &self.target,
            hello,
            serial.as_deref(),
            lan_ip,
            Instant::now(),
            *deadline,
        )
    }

    /// 记住本连接的 `adb serial -> client_id` 绑定。
    ///
    /// 目标只配置了 `adb:<serial>` 时，手机拔线后从 LAN 连回来的
    /// `client_id` 仍能命中同一个目标，而不是被当成其他手机拒绝。
    fn remember_bound_identity(&mut self) {
        let Some(peer) = self.peer else {
            return;
        };
        if !peer.ip().is_loopback() {
            return;
        }
        let Some(serial) = self
            .tunnel_serial
            .lock()
            .ok()
            .and_then(|serial| serial.clone())
        else {
            return;
        };
        let Some(hello) = self.client_hello.as_ref() else {
            return;
        };
        self.target.bind_client_id(&serial, &hello.client_id);
    }

    /// 结束身份等待：接受则上报 Connected，拒绝则发 CaptureReject 并回到监听。
    async fn finish_identity(
        &mut self,
        mode: ConnectionMode,
    ) -> Result<Option<StreamerMsg>, ConnectError> {
        match self.resolve_identity() {
            Some(IdentityDecision::Accept) | Some(IdentityDecision::AcceptFallback) => {
                self.remember_bound_identity();
                self.identity = IdentityGate::Resolved;
                if !self.announced {
                    self.announced = true;
                    return Ok(Some(self.connected_msg(mode)));
                }
                Ok(None)
            }
            Some(IdentityDecision::Reject) => {
                warn!(
                    "rejecting non-target phone at {:?}: preferred={:?}",
                    self.peer, self.target.preferred
                );
                if let TcpStreamerState::Streaming { framed, .. } = &mut self.state {
                    // 魔数后面的 body 直接是 CaptureReject，不再套一层
                    // CaptureEnvelope；手机端 parseIdentityReject 按这个约定解析。
                    let reject = CaptureReject {
                        reason: RejectReason::NotTarget as i32,
                    };
                    let mut payload =
                        Vec::with_capacity(IDENTITY_MAGIC.len() + reject.encoded_len());
                    payload.extend_from_slice(IDENTITY_MAGIC);
                    reject.encode(&mut payload).ok();
                    info!("sending CaptureReject payload={payload:02X?}");
                    if let Err(e) = framed.send(prost::bytes::Bytes::from(payload)).await {
                        warn!("failed to send CaptureReject: {e}");
                    }
                }
                self.relisten().await
            }
            None => Ok(None),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdentityDecision {
    Accept,
    AcceptFallback,
    Reject,
}

/// 身份闸门的纯决策函数，便于单测覆盖所有分支。
fn identity_decision(
    target: &ConnectionTargetConfig,
    hello: Option<&ClientHello>,
    serial: Option<&str>,
    lan_ip: Option<IpAddr>,
    now: Instant,
    deadline: Instant,
) -> Option<IdentityDecision> {
    if target.is_empty() {
        return Some(IdentityDecision::Accept);
    }

    let matched = target.match_peer(TargetPeer {
        client_id: hello.map(|hello| hello.client_id.as_str()),
        serial,
        lan_ip,
    });
    if matched.is_target {
        return Some(IdentityDecision::Accept);
    }
    if target.fallback_any {
        // 有身份就立即按 fallback 接入；没有身份则等满闸门时间，
        // 让新手机有机会先自报名称，再决定 fallback。
        return (hello.is_some() || now >= deadline).then_some(IdentityDecision::AcceptFallback);
    }
    (now >= deadline).then_some(IdentityDecision::Reject)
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
    }

    fn set_capture_demand(&mut self, enabled: bool) {
        self.capture.set_demand(enabled);
    }

    fn set_capture_degraded(&mut self, degraded: bool) {
        self.capture.set_degraded(degraded);
    }

    fn set_window_visible(&mut self, visible: bool) {
        if self.stream_config.is_window_visible != visible {
            info!("window visibility changed: {visible}");
            self.stream_config.is_window_visible = visible;
        }
    }

    fn status(&self) -> StreamerMsg {
        match &self.state {
            TcpStreamerState::Listening { .. } => StreamerMsg::Listening {
                ip: Some(self.ip),
                port: Some(self.port),
            },
            TcpStreamerState::Streaming { .. } => self.connected_msg(ConnectionMode::Tcp),
        }
    }

    async fn next(&mut self) -> Result<Option<StreamerMsg>, ConnectError> {
        let outcome = match &mut self.state {
            TcpStreamerState::Listening { listener } => {
                let (mut stream, addr) =
                    listener.accept().await.map_err(ConnectError::CantAccept)?;

                let mut buf1 = [0u8; CHECK_1.len()];

                // 畸形连接（端口扫描、旧进程、随手 nc）不能把整个监听器
                // 打掉：记录后继续 accept，保持“等待目标手机”的状态。
                if let Err(e) = stream.read_exact(&mut buf1).await {
                    warn!("handshake read failed from {addr}: {e}; continuing to listen");
                    return Ok(None);
                }

                if buf1 != CHECK_1.as_bytes() {
                    let s = String::from_utf8_lossy(&buf1);
                    warn!(
                        "handshake magic mismatch from {addr}: {} != {}; continuing to listen",
                        CHECK_1, s
                    );
                    return Ok(None);
                }

                if let Err(e) = stream.write_all(CHECK_2.as_bytes()).await {
                    warn!("handshake write failed to {addr}: {e}; continuing to listen");
                    return Ok(None);
                }

                // Enable TCP keepalive so a peer that vanishes without sending
                // FIN (e.g. Wi-Fi turned off) is detected instead of leaving the
                // read blocked on a half-open socket. Keepalive is an optional
                // hardening: if the platform rejects the option, warn and keep
                // the connection going instead of turning a best-effort socket
                // option into a fatal handshake failure.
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

                info!("connection accepted, remote address: {}", addr);
                self.peer = Some(addr);
                self.client_hello = None;

                let mut framed = Framed::new(stream, LengthDelimitedCodec::new());

                // On-demand handshake: only the TCP/ADB control channel sends
                // Capture messages. If the feature is off we stay silent here
                // and behave exactly like the legacy build.
                if self.capture.enabled {
                    self.capture.nonce = new_nonce();
                    self.capture.state = CaptureLinkStatus::Negotiating;
                    self.capture.ack_deadline = Some(Instant::now() + ACK_TIMEOUT);

                    let hello = CaptureHello {
                        protocol_version: CAPTURE_PROTOCOL_VERSION,
                        capabilities: CAPTURE_CAPABILITIES_ON_DEMAND,
                        nonce: self.capture.nonce,
                        capture_enabled: self.capture.effective_demand(),
                    };
                    let envelope = CaptureEnvelope {
                        payload: Some(Payload::Hello(hello)),
                    };

                    let payload = prost::bytes::Bytes::from(envelope.encode_to_vec());
                    if let Err(e) = framed.send(payload).await {
                        // Fail open: a hello write failure must not kill the audio
                        // connection; the peer simply stays on always-on capture.
                        warn!("failed to send CaptureHello: {e}; staying always-on");
                        self.capture.state = CaptureLinkStatus::Legacy;
                    } else {
                        info!(
                            "CaptureHello sent (nonce={}), awaiting ack within {:?}",
                            self.capture.nonce, ACK_TIMEOUT
                        );
                    }
                }

                // 目标锁定：请求手机身份。旧手机会把这个 oneof 当未知字段
                // 忽略；新手机在 ack 之后回 ClientHello。未配置目标时不发，
                // 保持与旧版本完全一致的握手。
                if self.target.is_empty() {
                    self.identity = IdentityGate::NotRequired;
                    self.announced = true;
                } else {
                    let request = CaptureEnvelope {
                        payload: Some(Payload::IdentityRequest(IdentityRequest {})),
                    };
                    if let Err(e) = framed
                        .send(prost::bytes::Bytes::from(request.encode_to_vec()))
                        .await
                    {
                        warn!("failed to send IdentityRequest: {e}; target lock disabled");
                        self.identity = IdentityGate::NotRequired;
                        self.announced = true;
                    } else {
                        info!(
                            "IdentityRequest sent, waiting up to {:?} for ClientHello",
                            IDENTITY_TIMEOUT
                        );
                        self.identity = IdentityGate::Pending {
                            deadline: Instant::now() + IDENTITY_TIMEOUT,
                        };
                        self.announced = false;
                    }
                }

                self.state = TcpStreamerState::Streaming {
                    framed,
                    disconnect_loop_detecter: 0,
                };

                Outcome::Msg(if self.announced {
                    Some(self.connected_msg(ConnectionMode::Tcp))
                } else {
                    None
                })
            }
            TcpStreamerState::Streaming {
                framed,
                disconnect_loop_detecter: _,
            } => {
                // Flush a debounced demand change once the control channel is
                // linked. Control frames are only ever written here, on TCP.
                if self.capture.demand_dirty && self.capture.state == CaptureLinkStatus::Linked {
                    self.capture.demand_dirty = false;
                    let control = CaptureControl {
                        enabled: self.capture.demand,
                    };
                    let envelope = CaptureEnvelope {
                        payload: Some(Payload::Control(control)),
                    };
                    let payload = prost::bytes::Bytes::from(envelope.encode_to_vec());
                    if let Err(e) = framed.send(payload).await {
                        // Fail open: a control write failure keeps the previous
                        // capture state instead of dropping the connection.
                        warn!("failed to send CaptureControl: {e}; keeping previous state");
                    } else {
                        debug!("CaptureControl enabled={}", self.capture.demand);
                    }
                }

                // 身份闸门超时：在读取下一帧之前先做决定，避免没有音频帧
                // 时一直卡在 Pending。
                if matches!(
                    self.identity,
                    IdentityGate::Pending { deadline, .. } if Instant::now() >= deadline
                ) {
                    return self.finish_identity(ConnectionMode::Tcp).await;
                }

                // While negotiating, race the read against the absolute ack
                // deadline recorded when the Hello was sent. The deadline is
                // not refreshed by incoming audio frames: a legacy peer that
                // streams audio but never answers still degrades to always-on
                // after ACK_TIMEOUT instead of staying Negotiating forever.
                let ack_deadline = (self.capture.state == CaptureLinkStatus::Negotiating)
                    .then_some(self.capture.ack_deadline)
                    .flatten();
                let identity_deadline = match &self.identity {
                    IdentityGate::Pending { deadline, .. } => Some(*deadline),
                    _ => None,
                };
                let read_deadline = match (ack_deadline, identity_deadline) {
                    (Some(ack), Some(identity)) => Some(ack.min(identity)),
                    (Some(ack), None) => Some(ack),
                    (None, Some(identity)) => Some(identity),
                    (None, None) => None,
                };

                let frame_result = match read_deadline {
                    Some(deadline) => {
                        match tokio::time::timeout_at(deadline.into(), framed.next()).await {
                            Ok(inner) => inner,
                            Err(_) => {
                                if ack_deadline.is_some_and(|ack| Instant::now() >= ack) {
                                    info!(
                                        "no CaptureHelloAck within {ACK_TIMEOUT:?} of the Hello; \
                                     legacy phone, fail-open always-on"
                                    );
                                    self.capture.ack_timed_out();
                                    return Ok(Some(StreamerMsg::CaptureLink(
                                        CaptureLinkStatus::Legacy,
                                    )));
                                }
                                // 身份超时：交给下一轮开头的闸门判定处理。
                                return Ok(None);
                            }
                        }
                    }
                    None => framed.next().await,
                };

                match frame_result {
                    Some(Ok(frame)) => {
                        // 身份帧带魔数前缀，优先于其它解码；避免把音频帧
                        // 误判成空 ClientHello。
                        if frame.len() >= IDENTITY_MAGIC.len()
                            && &frame[..IDENTITY_MAGIC.len()] == IDENTITY_MAGIC
                        {
                            let pending_deadline = match &self.identity {
                                IdentityGate::Pending { deadline, .. } => Some(*deadline),
                                _ => None,
                            };
                            if let Some(deadline) = pending_deadline {
                                match ClientHello::decode(&frame[IDENTITY_MAGIC.len()..]) {
                                    Ok(hello) => {
                                        info!(
                                            "ClientHello received: id={} name={} transport={}",
                                            hello.client_id, hello.name, hello.transport_hint
                                        );
                                        self.client_hello = Some(hello);
                                        self.identity = IdentityGate::Pending { deadline };
                                        return self.finish_identity(ConnectionMode::Tcp).await;
                                    }
                                    Err(e) => {
                                        warn!("malformed ClientHello ignored: {e}");
                                    }
                                }
                            }
                            return Ok(None);
                        }

                        // A frame that decodes as a CaptureHelloAck is consumed in
                        // every state. A mismatched or late ack must never reach
                        // the audio decoder: the ack's varint fields clash with the
                        // audio packet's length-delimited buffer, and a decoder
                        // mismatch would surface as a Fatal deserializer error
                        // that drops the stream.
                        let mut ack_consumed = false;
                        if let Ok(ack) = CaptureHelloAck::decode(&frame[..]) {
                            match self.capture.state {
                                CaptureLinkStatus::Negotiating
                                    if ack_matches(&ack, self.capture.nonce) =>
                                {
                                    info!(
                                        "CaptureHelloAck matched (nonce={}), on-demand linked",
                                        ack.nonce
                                    );
                                    self.capture.state = CaptureLinkStatus::Linked;
                                    self.capture.ack_deadline = None;
                                    // Re-emit the current demand now that the
                                    // control channel is live.
                                    self.capture.demand_dirty = true;
                                    return Ok(Some(StreamerMsg::CaptureLink(
                                        CaptureLinkStatus::Linked,
                                    )));
                                }
                                CaptureLinkStatus::Negotiating => {
                                    warn!(
                                        "CaptureHelloAck nonce/version mismatch (got {}, expected {}); \
                                         legacy, fail-open",
                                        ack.nonce, self.capture.nonce
                                    );
                                    self.capture.state = CaptureLinkStatus::Legacy;
                                }
                                other => {
                                    warn!(
                                        "late/stray CaptureHelloAck ignored (state={other:?}, ack nonce={})",
                                        ack.nonce
                                    );
                                }
                            }
                            ack_consumed = true;
                        }

                        if ack_consumed {
                            Outcome::Msg(None)
                        } else if !self.identity_ready() {
                            // 身份未判定前不把音频写进 playout，避免非目标
                            // 手机在 800ms 闸门内混入声音。
                            Outcome::Msg(None)
                        } else {
                            match AudioPacketMessage::decode(&frame[..]) {
                                Ok(packet) => {
                                    let buffer_size = packet.buffer.len();
                                    let sample_rate = packet.sample_rate;

                                    match self
                                        .stream_config
                                        .process_audio_packet(packet, &mut self.process_cache)
                                    {
                                        Ok(Some(buffer)) => {
                                            debug!("received {} bytes", buffer_size);
                                            Outcome::Msg(Some(StreamerMsg::UpdateAudioWave {
                                                data: AudioPacketMessage::to_wave_data(
                                                    &buffer,
                                                    sample_rate,
                                                ),
                                            }))
                                        }
                                        _ => Outcome::Msg(None),
                                    }
                                }
                                Err(e) => Outcome::Fatal(ConnectError::WriteError(
                                    WriteError::Deserializer(e),
                                )),
                            }
                        }
                    }

                    Some(Err(e)) => match e.kind() {
                        io::ErrorKind::TimedOut => Outcome::Msg(None), // timeout use to check for input on stdin
                        io::ErrorKind::WouldBlock => Outcome::Msg(None), // trigger on Linux when there is no stream input
                        _ => {
                            warn!("stream error: {e}, going back to listening");
                            Outcome::Drop
                        }
                    },
                    None => Outcome::Drop,
                }
            }
        };

        match outcome {
            Outcome::Msg(msg) => Ok(msg),
            Outcome::Drop => self.relisten().await,
            Outcome::Fatal(e) => Err(e),
        }
    }
}

impl TcpStreamer {
    /// Drop the active connection and rebind the same port, going back to
    /// `Listening` with a bounded exponential backoff. Used after a recoverable
    /// drop so another phone can reconnect without a manual Connect.
    async fn relisten(&mut self) -> Result<Option<StreamerMsg>, ConnectError> {
        info!(
            "connection closed, waiting to listen again on {}",
            self.port
        );

        let mut attempts = 0u32;
        loop {
            match bind_reusable(self.ip, self.port).await {
                Ok(listener) => {
                    self.process_cache.clear();
                    self.peer = None;
                    self.identity = IdentityGate::NotRequired;
                    self.client_hello = None;
                    self.announced = false;
                    self.state = TcpStreamerState::Listening { listener };

                    info!(
                        "TCP server listening on {}:{} after {} rebind attempt(s)",
                        self.ip,
                        self.port,
                        attempts + 1
                    );

                    return Ok(Some(StreamerMsg::Listening {
                        ip: Some(self.ip),
                        port: Some(self.port),
                    }));
                }
                Err(e) => {
                    let delay = rebind_delay(attempts);

                    if attempts >= REBIND_MAX_RETRIES {
                        error!(
                            "can't rebind {}:{} after {} attempts: {e}",
                            self.ip,
                            self.port,
                            attempts + 1
                        );
                        return Err(e);
                    }

                    warn!(
                        "can't rebind {}:{}: {e}; retry {}/{} in {:?}",
                        self.ip,
                        self.port,
                        attempts + 1,
                        REBIND_MAX_RETRIES,
                        delay
                    );
                    tokio::time::sleep(delay).await;
                    attempts += 1;
                }
            }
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

/// Exponential backoff between rebind attempts: 500ms, 1s, 2s, 4s, capped at 5s.
fn rebind_delay(attempt: u32) -> Duration {
    let mut delay = REBIND_INITIAL_DELAY;
    for _ in 0..attempt {
        delay = delay
            .saturating_mul(REBIND_BACKOFF_FACTOR)
            .min(REBIND_MAX_DELAY);
    }
    delay
}

enum Outcome {
    Msg(Option<StreamerMsg>),
    /// the connection dropped; rebind the port and go back to listening
    Drop,
    /// unrecoverable protocol/device error, propagate to the runner
    Fatal(ConnectError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ack_timeout_is_800ms() {
        // The PC waits 800ms for a matching ack; anything slower is treated as
        // a legacy peer and fails open to always-on capture.
        assert_eq!(ACK_TIMEOUT, Duration::from_millis(800));
    }

    fn client_hello(client_id: &str) -> ClientHello {
        ClientHello {
            client_id: client_id.to_string(),
            name: "Test phone".into(),
            model: "Test".into(),
            transport_hint: "usb".into(),
            protocol_version: 1,
        }
    }

    #[test]
    fn identity_gate_accepts_matching_adb_serial_without_client_hello() {
        let target = ConnectionTargetConfig {
            preferred: vec!["adb:9e779dea".into()],
            fallback_any: false,
            ..Default::default()
        };
        let now = Instant::now();

        assert_eq!(
            identity_decision(&target, None, Some("9e779dea"), None, now, now),
            Some(IdentityDecision::Accept)
        );
    }

    #[test]
    fn identity_gate_accepts_matching_client_id_over_lan() {
        let target = ConnectionTargetConfig {
            preferred: vec!["id:phone-a".into()],
            fallback_any: false,
            ..Default::default()
        };
        let hello = client_hello("phone-a");
        let now = Instant::now();

        assert_eq!(
            identity_decision(
                &target,
                Some(&hello),
                None,
                Some("192.168.3.26".parse().unwrap()),
                now,
                now
            ),
            Some(IdentityDecision::Accept)
        );
    }

    #[test]
    fn identity_gate_waits_then_rejects_non_target_without_fallback() {
        let target = ConnectionTargetConfig {
            preferred: vec!["adb:9e779dea".into()],
            fallback_any: false,
            ..Default::default()
        };
        let hello = client_hello("other-phone");
        let now = Instant::now();
        let deadline = now + IDENTITY_TIMEOUT;

        assert_eq!(
            identity_decision(&target, Some(&hello), Some("aaaa"), None, now, deadline),
            None,
            "still waiting for a ClientHello/timeout"
        );
        assert_eq!(
            identity_decision(
                &target,
                Some(&hello),
                Some("aaaa"),
                None,
                deadline,
                deadline
            ),
            Some(IdentityDecision::Reject)
        );
    }

    #[test]
    fn identity_gate_allows_non_target_when_fallback_is_on() {
        let target = ConnectionTargetConfig {
            preferred: vec!["adb:9e779dea".into()],
            fallback_any: true,
            ..Default::default()
        };
        let hello = client_hello("other-phone");
        let now = Instant::now();

        assert_eq!(
            identity_decision(&target, Some(&hello), Some("aaaa"), None, now, now),
            Some(IdentityDecision::AcceptFallback)
        );
    }

    #[test]
    fn identity_gate_waits_for_identity_before_fallback_without_hello() {
        let target = ConnectionTargetConfig {
            preferred: vec!["adb:9e779dea".into()],
            fallback_any: true,
            ..Default::default()
        };
        let now = Instant::now();
        let deadline = now + IDENTITY_TIMEOUT;

        assert_eq!(
            identity_decision(&target, None, Some("aaaa"), None, now, deadline),
            None,
            "wait for ClientHello so the UI can show the phone name"
        );
        assert_eq!(
            identity_decision(&target, None, Some("aaaa"), None, deadline, deadline),
            Some(IdentityDecision::AcceptFallback)
        );
    }

    #[test]
    fn no_target_bypasses_the_identity_gate() {
        let target = ConnectionTargetConfig::default();
        let now = Instant::now();

        assert_eq!(
            identity_decision(&target, None, None, None, now, now),
            Some(IdentityDecision::Accept)
        );
    }

    #[test]
    fn identity_magic_prefixes_a_capture_reject() {
        let reject = CaptureReject {
            reason: RejectReason::NotTarget as i32,
        };
        let mut payload = Vec::from(*IDENTITY_MAGIC);
        payload.extend(reject.encode_to_vec());

        assert_eq!(&payload[..4], IDENTITY_MAGIC);
        // 魔数后的 body 必须直接解码成 CaptureReject；不能再套一层
        // CaptureEnvelope，否则手机端只会读到默认 reason=0。
        let decoded = CaptureReject::decode(&payload[4..]).unwrap();
        assert_eq!(decoded.reason, RejectReason::NotTarget as i32);
    }

    #[test]
    fn ack_matches_version_and_nonce() {
        let ack = CaptureHelloAck {
            protocol_version: CAPTURE_PROTOCOL_VERSION,
            capabilities: CAPTURE_CAPABILITIES_ON_DEMAND,
            nonce: 42,
        };

        assert!(ack_matches(&ack, 42));
        // Wrong nonce: a stale/echoed ack must not link the channel.
        assert!(!ack_matches(&ack, 43));

        let wrong_version = CaptureHelloAck {
            protocol_version: 9,
            capabilities: CAPTURE_CAPABILITIES_ON_DEMAND,
            nonce: 42,
        };
        assert!(!ack_matches(&wrong_version, 42));
    }

    #[test]
    fn disabled_channel_stays_inactive_and_ignores_demand() {
        let mut channel = CaptureChannel::new(false);
        assert_eq!(channel.state, CaptureLinkStatus::Inactive);

        channel.set_demand(true);
        // A disabled feature never marks a control frame dirty.
        assert!(!channel.demand_dirty);
    }

    #[test]
    fn demand_before_link_is_not_flushed() {
        let mut channel = CaptureChannel::new(true);
        channel.state = CaptureLinkStatus::Negotiating;

        channel.set_demand(true);
        assert!(!channel.demand_dirty);
    }

    #[test]
    fn ack_timeout_falls_back_to_legacy_fail_open() {
        let mut channel = CaptureChannel::new(true);
        channel.state = CaptureLinkStatus::Negotiating;
        channel.ack_deadline = Some(Instant::now() + ACK_TIMEOUT);
        channel.demand = true;

        channel.ack_timed_out();

        assert_eq!(channel.state, CaptureLinkStatus::Legacy);
        assert!(channel.ack_deadline.is_none());
        // Cached demand survives, but must not produce a control frame.
        assert!(!channel.demand_dirty);
    }

    #[test]
    fn ack_deadline_is_absolute_and_not_refreshed_by_incoming_frames() {
        // The deadline is stamped when the Hello is sent. Continuous audio
        // frames arriving during negotiation must not push it back: once the
        // absolute instant passes, the channel reports timed out regardless of
        // how many frames were consumed in between.
        let mut channel = CaptureChannel::new(true);
        let now = Instant::now();
        channel.ack_deadline = Some(now + ACK_TIMEOUT);

        assert!(!channel.ack_deadline_elapsed(now));
        assert!(!channel.ack_deadline_elapsed(now + ACK_TIMEOUT / 2));
        assert!(channel.ack_deadline_elapsed(now + ACK_TIMEOUT));
        assert!(channel.ack_deadline_elapsed(now + ACK_TIMEOUT + Duration::from_millis(1)));
    }

    #[test]
    fn legacy_channel_keeps_demand_but_never_sends() {
        let mut channel = CaptureChannel::new(true);
        channel.state = CaptureLinkStatus::Legacy;

        channel.set_demand(true);
        // Legacy peer: the cached demand must not produce a control frame.
        assert!(!channel.demand_dirty);
    }

    #[test]
    fn linked_channel_marks_demand_dirty() {
        let mut channel = CaptureChannel::new(true);
        channel.state = CaptureLinkStatus::Linked;

        channel.set_demand(true);
        assert!(channel.demand_dirty);
    }

    #[test]
    fn degraded_forces_always_on_before_and_after_link() {
        // Probe source unavailable / endpoint missing / COM failure / non-Windows
        // all surface as Degraded; the phone-facing demand must be on in every
        // state, both before the Hello and after linking.
        let mut before_link = CaptureChannel::new(true);
        before_link.state = CaptureLinkStatus::Negotiating;

        before_link.set_degraded(true);
        assert!(before_link.effective_demand());
        assert!(before_link.demand);
        // Not linked yet: nothing to flush, but the cached demand is on.
        assert!(!before_link.demand_dirty);

        let mut linked = CaptureChannel::new(true);
        linked.state = CaptureLinkStatus::Linked;
        linked.set_demand(false);

        linked.set_degraded(true);
        // Degradation while linked flushes Control(true).
        assert!(linked.demand_dirty);
        assert!(linked.effective_demand());
    }

    #[test]
    fn degraded_ignores_demand_false_so_phone_is_never_muted() {
        let mut channel = CaptureChannel::new(true);
        channel.state = CaptureLinkStatus::Linked;
        channel.set_degraded(true);
        channel.demand_dirty = false;

        // A late/queued false demand must not pull the phone back to muted
        // while the source is degraded.
        channel.set_demand(false);
        assert!(channel.demand, "degraded demand stays on");
        assert!(channel.effective_demand());
        assert!(!channel.demand_dirty);
    }

    #[test]
    fn recovery_clears_degradation_and_allows_demand_false_again() {
        let mut channel = CaptureChannel::new(true);
        channel.state = CaptureLinkStatus::Linked;
        channel.set_degraded(true);

        // A later healthy snapshot clears degradation; normal demand resumes.
        channel.set_degraded(false);
        channel.set_demand(false);
        assert!(!channel.degraded);
        assert!(!channel.demand);
        assert!(!channel.effective_demand());
        assert!(channel.demand_dirty);
    }

    #[test]
    fn degraded_demand_overrides_cached_off_demand_on_hello() {
        // The Hello advertises the effective demand: a degraded session must
        // send capture_enabled=true even if the last cached demand was off.
        let mut channel = CaptureChannel::new(true);
        channel.set_demand(false);
        assert!(!channel.effective_demand());

        channel.set_degraded(true);
        assert!(channel.effective_demand());
    }

    #[test]
    fn replayed_degraded_seed_starts_always_on() {
        // Runner replay onto a fresh channel after a pre-Connect one-shot
        // Degraded: degraded=true wins over the stale cached demand=false, so
        // the Hello advertises always-on even before any Control frame arrives.
        let mut channel = CaptureChannel::new(true);
        channel.set_degraded(true);
        channel.set_demand(false);

        assert!(channel.degraded);
        assert!(channel.demand);
        assert!(channel.effective_demand());
    }

    #[test]
    fn replayed_recovered_seed_starts_off_then_follows_demand() {
        // Runner replay after recovery: the fresh channel starts idle, and
        // subsequent demand updates drive it on and off normally.
        let mut channel = CaptureChannel::new(true);
        channel.set_degraded(false);
        channel.set_demand(false);

        assert!(!channel.degraded);
        assert!(!channel.demand);
        assert!(!channel.effective_demand());

        channel.state = CaptureLinkStatus::Linked;
        channel.set_demand(true);
        assert!(channel.effective_demand());
        assert!(channel.demand_dirty);

        channel.set_demand(false);
        assert!(!channel.effective_demand());
    }

    #[test]
    fn rebind_delay_grows_then_caps() {
        let cases = [
            (0, 500),
            (1, 1000),
            (2, 2000),
            (3, 4000),
            (4, 5000),
            (5, 5000),
            (6, 5000),
            (7, 5000),
        ];

        for (attempt, expected_ms) in cases {
            assert_eq!(
                rebind_delay(attempt),
                Duration::from_millis(expected_ms),
                "attempt {attempt}"
            );
        }
    }
}
