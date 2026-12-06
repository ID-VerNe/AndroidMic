use either::Either;
use futures::channel::mpsc::UnboundedSender;
use futures::Stream;
use futures::{
    future::{self},
    pin_mut,
};
use std::collections::HashMap;
use std::fmt::Debug;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::{self, Sender};

use crate::audio::{AudioProcessParams, playout::PlayoutWriter};
use crate::config::{ConnectionMode, ConnectionTargetConfig, TcpKeepaliveConfig};
use crate::streamer::{StreamerTrait, WriteError};

use super::{AudioStream, ConnectError, DummyStreamer, Streamer, tcp_streamer, udp_streamer};

#[derive(Debug)]
pub enum ConnectOption {
    Tcp {
        ip: IpAddr,
        port: u16,
        keepalive: TcpKeepaliveConfig,
        on_demand_enabled: bool,
        target: ConnectionTargetConfig,
    },
    Udp {
        ip: IpAddr,
        port: u16,
    },
    #[cfg(feature = "adb")]
    Adb {
        port: u16,
        keepalive: TcpKeepaliveConfig,
        on_demand_enabled: bool,
        target: ConnectionTargetConfig,
    },
    /// One wildcard listener for both paths: `adb reverse` for a wired device,
    /// the LAN for everything else.
    #[cfg(feature = "adb")]
    Auto {
        port: u16,
        keepalive: TcpKeepaliveConfig,
        on_demand_enabled: bool,
        /// LAN address handed to the phone so it can fall back after an unplug.
        fallback_ip: Option<IpAddr>,
        target: ConnectionTargetConfig,
    },
    #[cfg(feature = "usb")]
    Usb,
}

/// The transport an accepted connection actually arrived on. Reported from the
/// live peer address, not from the configured mode, so the status line stays
/// correct when the path changes under a fixed config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportPath {
    /// USB cable via the `adb reverse` tunnel.
    Wired,
    /// Wi-Fi / LAN peer at this address.
    Lan(IpAddr),
}

/// 一台已连接手机的可读身份。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientInfo {
    pub client_id: String,
    pub name: String,
    pub model: String,
    /// `usb` / `lan`，来自手机自报，或由对端地址推导。
    pub transport_hint: String,
    /// 是否命中 `connection_target.preferred`。
    pub is_target: bool,
    /// 是否是目标不可用时的 fallback 接入。
    pub fallback: bool,
    /// 命中的候选（`adb:...` / `lan:...` / `id:...`）。
    pub matched_by: Option<String>,
}

/// On-demand capture negotiation state reported by the transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureLinkStatus {
    /// Feature disabled, or a transport that cannot carry the control channel:
    /// no `CaptureHello` is sent.
    Inactive,
    /// `CaptureHello` sent, awaiting a matching `CaptureHelloAck`.
    Negotiating,
    /// Ack matched the nonce: on-demand capture is linked.
    Linked,
    /// No matching ack within the timeout: legacy phone, stay always-on.
    Legacy,
}

/// Latest on-demand capture demand/degradation, cached in the runner.
///
/// A one-shot Degraded (source construction failure, non-Windows, spawn
/// failure, panic) or a demand update can arrive before the first Connect,
/// while the active streamer is the `DummyStreamer` (whose hooks are no-ops).
/// The runner keeps the latest state here and replays it onto every fresh
/// streamer so a new channel starts in the correct fail-open state instead of
/// `degraded=false, demand=false`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CaptureDemandState {
    degraded: bool,
    demand: bool,
}

impl CaptureDemandState {
    fn record_demand(&mut self, enabled: bool) {
        self.demand = enabled;
    }

    fn record_degraded(&mut self, degraded: bool) {
        self.degraded = degraded;
    }

    /// Replay the cached state onto a fresh streamer: degradation first, so a
    /// forced-on state wins, then the cached demand.
    fn replay_on(&self, streamer: &mut impl StreamerTrait) {
        streamer.set_capture_degraded(self.degraded);
        streamer.set_capture_demand(self.demand);
    }
}

/// App -> Streamer
pub enum StreamerCommand {
    Connect {
        connect_options: ConnectOption,
        buff: PlayoutWriter,
        audio_params: AudioProcessParams,
        is_window_visible: bool,
    },
    ReconfigureStream {
        buff: PlayoutWriter,
        audio_params: AudioProcessParams,
        is_window_visible: bool,
    },
    SetWindowVisible(bool),
    /// Debounced on-demand demand from the PC session watcher. Only honoured
    /// once the control channel is linked; otherwise ignored (fail-open).
    SetCaptureDemand(bool),
    /// Local probe source degraded/recovered. Degradation forces capture on.
    SetCaptureDegraded(bool),
    /// 混音设备选择与每路音量/静音。轻量更新，不重建音频输出。
    SetMixSettings {
        clients: Vec<String>,
        gains: HashMap<String, f32>,
        mutes: Vec<String>,
    },
    Stop,
}

impl Debug for StreamerCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect {
                connect_options,
                buff: _,
                audio_params,
                is_window_visible,
            } => f
                .debug_struct("Connect")
                .field("connect_options", connect_options)
                .field("audio_params", audio_params)
                .field("is_window_visible", is_window_visible)
                .finish(),
            Self::ReconfigureStream {
                buff: _,
                audio_params,
                is_window_visible,
            } => f
                .debug_struct("ReconfigureStream")
                .field("audio_params", audio_params)
                .field("is_window_visible", is_window_visible)
                .finish(),
            Self::Stop => write!(f, "Stop"),
            Self::SetMixSettings {
                clients,
                gains,
                mutes,
            } => f
                .debug_struct("SetMixSettings")
                .field("clients", clients)
                .field("gains", gains)
                .field("mutes", mutes)
                .finish(),
            Self::SetWindowVisible(visible) => write!(f, "SetWindowVisible({visible})"),
            Self::SetCaptureDemand(enabled) => write!(f, "SetCaptureDemand({enabled})"),
            Self::SetCaptureDegraded(degraded) => write!(f, "SetCaptureDegraded({degraded})"),
        }
    }
}

/// Streamer -> App
/// 一台可参与混音的在线手机，或用户已勾选但当前不在线的占位项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MixDevice {
    pub client_id: String,
    pub name: String,
    /// `usb` / `lan`；离线占位项为空。
    pub transport_hint: String,
    /// 当前是否已挂到混音 lane。
    pub in_mix: bool,
    /// 是否在线；`false` 表示已勾选但当前不可用（仍可取消勾选）。
    pub online: bool,
}

/// 一路混音的实时电平（gain/mute 之后），用于 UI 电平表。
#[derive(Debug, Clone, PartialEq)]
pub struct MixLevel {
    pub client_id: String,
    /// 0.0 起；可能大于 1.0（增益 >100%），UI 自行截断显示。
    pub peak: f32,
}

#[derive(Debug, Clone)]
pub enum StreamerMsg {
    UpdateAudioWave {
        data: Vec<(f32, f32)>,
    },
    Error(String),
    Listening {
        ip: Option<IpAddr>,
        port: Option<u16>,
    },
    Connected {
        ip: Option<IpAddr>,
        port: Option<u16>,
        mode: ConnectionMode,
        /// Live transport of this connection, when the streamer knows it.
        path: Option<TransportPath>,
        /// 手机身份；旧手机没有 `ClientHello` 时为合成信息。
        client: Option<ClientInfo>,
    },
    Ready(Sender<StreamerCommand>),
    /// On-demand capture negotiation result for the current connection.
    CaptureLink(CaptureLinkStatus),
    /// 当前在线且支持时间戳混音的手机列表；集合变化时才上报。
    MixDevices(Vec<MixDevice>),
    /// 各路混音电平；约每 100 ms 上报一次，lane 清空时上报空列表。
    MixLevels(Vec<MixLevel>),
}

impl StreamerMsg {
    fn is_error(&self) -> bool {
        matches!(self, StreamerMsg::Error(..))
    }
}

/// 把消息交给 UI。通道是无界的：UI 渲染再慢也不能反压音频循环，
/// 否则混音节拍会跟着界面帧率走（#82）。
async fn send(sender: &mut UnboundedSender<StreamerMsg>, msg: StreamerMsg) {
    let _ = sender.unbounded_send(msg);
}

/// 音频/网络事件循环跑在自己的线程和 runtime 上，不依附 iced 的订阅 executor。
///
/// 在 UI 线程里这条循环的轮询频率只有约 20 Hz（界面一帧的渲染时间就足以把
/// 混音 tick 拖过 50 ms），是 #82 里 60–80 ms 一拍的直接来源。
pub fn sub() -> impl Stream<Item = StreamerMsg> {
    let (msg_tx, msg_rx) = futures::channel::mpsc::unbounded::<StreamerMsg>();
    let spawn = std::thread::Builder::new()
        .name("streamer-loop".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(e) => {
                    error!("cannot start the streamer runtime: {e}");
                    return;
                }
            };
            runtime.block_on(run_streamer(msg_tx));
        });
    if let Err(e) = spawn {
        error!("cannot start the streamer thread: {e}");
    }
    msg_rx
}

async fn run_streamer(mut sender: UnboundedSender<StreamerMsg>) {
    let (command_sender, mut command_receiver) = mpsc::channel(100);

        let mut streamer: Streamer = DummyStreamer::new();
        // Latest on-demand state, retained across streamer swaps and reconnects.
        let mut capture_state = CaptureDemandState::default();

        send(&mut sender, StreamerMsg::Ready(command_sender)).await;

        loop {
            // UI 侧订阅被重建/销毁时关掉通道，这个线程和 runtime 跟着退出。
            if sender.is_closed() {
                break;
            }
            let either = {
                let recv_future = command_receiver.recv();
                let process_future = streamer.next();

                pin_mut!(recv_future);
                pin_mut!(process_future);

                // This map it to remove the weird lifetime of future::Either
                match future::select(recv_future, process_future).await {
                    future::Either::Left((res, _)) => Either::Left(res),
                    future::Either::Right((res, _)) => Either::Right(res),
                }
            };

            match either {
                Either::Left(command) => {
                    let Some(command) = command else {
                        // UI 已经丢掉命令通道：没有必要继续跑音频循环。
                        break;
                    };
                    {
                        info!("received command {command:?}");
                        match command {
                            StreamerCommand::Connect {
                                connect_options,
                                buff,
                                audio_params,
                                is_window_visible,
                            } => {
                                let stream_config =
                                    AudioStream::new(buff, audio_params, is_window_visible);
                                let new_streamer: Result<Streamer, ConnectError> =
                                    match connect_options {
                                        ConnectOption::Tcp {
                                            ip,
                                            port,
                                            keepalive,
                                            on_demand_enabled,
                                            target,
                                        } => tcp_streamer::new(
                                            ip,
                                            port,
                                            stream_config,
                                            keepalive,
                                            on_demand_enabled,
                                            target,
                                            1,
                                            Arc::new(Mutex::new(
                                                tcp_streamer::ReversePortMap::new(port, 1),
                                            )),
                                        )
                                        .await
                                        .map(Streamer::from),
                                        #[cfg(feature = "adb")]
                                        ConnectOption::Adb {
                                            port,
                                            keepalive,
                                            on_demand_enabled,
                                            target,
                                        } => crate::streamer::adb_streamer::new(
                                            port,
                                            stream_config,
                                            keepalive,
                                            on_demand_enabled,
                                            target,
                                        )
                                        .await
                                        .map(Streamer::from),
                                        #[cfg(feature = "adb")]
                                        ConnectOption::Auto {
                                            port,
                                            keepalive,
                                            on_demand_enabled,
                                            fallback_ip,
                                            target,
                                        } => crate::streamer::auto_streamer::new(
                                            port,
                                            stream_config,
                                            keepalive,
                                            on_demand_enabled,
                                            fallback_ip,
                                            target,
                                        )
                                        .await
                                        .map(Streamer::from),
                                        ConnectOption::Udp { ip, port } => {
                                            udp_streamer::new(ip, port, stream_config)
                                                .await
                                                .map(Streamer::from)
                                        }
                                        #[cfg(feature = "usb")]
                                        ConnectOption::Usb => {
                                            crate::streamer::usb_streamer::new(stream_config)
                                                .await
                                                .map(Streamer::from)
                                        }
                                    };

                                match new_streamer {
                                    Ok(mut new_streamer) => {
                                        send(&mut sender, new_streamer.status()).await;
                                        drop(streamer);
                                        // Replay the cached on-demand state onto the
                                        // fresh streamer: a one-shot Degraded that
                                        // arrived before this Connect (or while the
                                        // streamer was a Dummy) must reach the new
                                        // channel so its Hello advertises always-on.
                                        capture_state.replay_on(&mut new_streamer);
                                        streamer = new_streamer;
                                    }
                                    Err(e) => {
                                        error!("{e}");
                                        send(&mut sender, StreamerMsg::Error(e.to_string())).await;
                                    }
                                }
                            }
                            StreamerCommand::ReconfigureStream {
                                buff,
                                audio_params,
                                is_window_visible,
                            } => {
                                let stream_config =
                                    AudioStream::new(buff, audio_params, is_window_visible);

                                streamer.reconfigure_stream(stream_config);
                            }
                            StreamerCommand::SetMixSettings {
                                clients,
                                gains,
                                mutes,
                            } => {
                                streamer.set_mix_settings(clients, gains, mutes);
                            }
                            StreamerCommand::Stop => {
                                drop(streamer);
                                streamer = DummyStreamer::new();
                            }
                            StreamerCommand::SetWindowVisible(visible) => {
                                streamer.set_window_visible(visible);
                            }
                            StreamerCommand::SetCaptureDemand(enabled) => {
                                capture_state.record_demand(enabled);
                                streamer.set_capture_demand(enabled);
                            }
                            StreamerCommand::SetCaptureDegraded(degraded) => {
                                capture_state.record_degraded(degraded);
                                streamer.set_capture_degraded(degraded);
                            }
                        }
                    }
                }
                Either::Right(res) => match res {
                    Ok(status) => {
                        if let Some(status) = status {
                            send(&mut sender, status).await;
                        }
                    }
                    Err(connect_error) => {
                        error!("{connect_error}");

                        if !matches!(
                            connect_error,
                            ConnectError::WriteError(WriteError::BufferOverfilled(..))
                        ) {
                            send(&mut sender, StreamerMsg::Error(connect_error.to_string())).await;
                            streamer = DummyStreamer::new();
                        }
                    }
                },
            }
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal streamer double recording only the on-demand hooks; every other
    /// trait method is unreachable in these unit tests.
    struct FakeStreamer {
        degraded: Option<bool>,
        demand: Option<bool>,
    }

    impl StreamerTrait for FakeStreamer {
        async fn next(&mut self) -> Result<Option<StreamerMsg>, ConnectError> {
            std::future::pending::<()>().await;
            unreachable!()
        }

        fn reconfigure_stream(&mut self, _config: AudioStream) {}

        fn set_window_visible(&mut self, _visible: bool) {}

        fn status(&self) -> StreamerMsg {
            unreachable!()
        }

        fn set_capture_demand(&mut self, enabled: bool) {
            self.demand = Some(enabled);
        }

        fn set_capture_degraded(&mut self, degraded: bool) {
            self.degraded = Some(degraded);
        }
    }

    #[test]
    fn cached_degraded_state_is_replayed_to_a_new_streamer() {
        // One-shot Degraded before Connect (source failure / non-Windows / spawn
        // failure / panic, watcher thread exits): the runner cached degraded=true
        // with the stale cached demand=false, then replays onto the fresh streamer.
        let mut state = CaptureDemandState::default();
        state.record_degraded(true);
        state.record_demand(false);

        let mut fake = FakeStreamer {
            degraded: None,
            demand: None,
        };
        state.replay_on(&mut fake);

        assert_eq!(fake.degraded, Some(true));
        assert_eq!(fake.demand, Some(false));
    }

    #[test]
    fn recovered_state_replays_off_and_still_follows_demand() {
        // After recovery the cached state is degraded=false, demand=false; the
        // fresh channel starts idle and later demand drives it normally.
        let mut state = CaptureDemandState::default();
        state.record_degraded(false);
        state.record_demand(false);

        let mut fake = FakeStreamer {
            degraded: None,
            demand: None,
        };
        state.replay_on(&mut fake);
        assert_eq!(fake.degraded, Some(false));
        assert_eq!(fake.demand, Some(false));

        state.record_demand(true);
        state.replay_on(&mut fake);
        assert_eq!(fake.demand, Some(true));
    }
}
