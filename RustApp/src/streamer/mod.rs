use anyhow::Result;
use enum_dispatch::enum_dispatch;
use prost::DecodeError;
use rtrb::chunks::ChunkError;
use std::{collections::HashMap, fmt::Debug, io, time::Duration};
use tcp_streamer::TcpStreamer;
use thiserror::Error;
use udp_streamer::UdpStreamer;

#[cfg(feature = "adb")]
mod adb_streamer;
#[cfg(feature = "adb")]
mod auto_streamer;
#[cfg(feature = "adb")]
use adb_streamer::AdbStreamer;
#[cfg(feature = "adb")]
use auto_streamer::AutoStreamer;

mod message;
mod streamer_runner;
mod tcp_streamer;
mod udp_streamer;

#[cfg(feature = "usb")]
mod usb;
#[cfg(feature = "usb")]
mod usb_streamer;
#[cfg(feature = "usb")]
use crate::streamer::usb_streamer::UsbStreamer;

pub use message::AudioPacketMessage;

/// 设置页“目标手机”列表：可用的 adb 设备（serial + model）。
///
/// `wired_only` 对应 Auto 模式：只有 USB 设备会建 loopback tunnel，列出
/// 无线调试设备会得到永远无法命中的选项。手动 ADB 模式仍可使用无线设备。
#[cfg(feature = "adb")]
pub async fn probe_adb_targets(wired_only: bool) -> Vec<(String, String)> {
    adb_streamer::probe_devices()
        .await
        .map(|devices| {
            devices
                .into_iter()
                .filter(|device| match device.kind {
                    adb_streamer::DeviceKind::Wired => true,
                    adb_streamer::DeviceKind::Wireless | adb_streamer::DeviceKind::Emulator => {
                        !wired_only
                    }
                    _ => false,
                })
                .map(|device| (device.serial, device.model.unwrap_or_default()))
                .collect()
        })
        .unwrap_or_default()
}
pub use streamer_runner::{
    CaptureLinkStatus, ClientInfo, ConnectOption, MixDevice, MixLevel, StreamerCommand,
    StreamerMsg, TransportPath, sub,
};

use crate::{
    audio::{AudioProcessParams, playout::PlayoutWriter},
    config::AudioFormat,
};

pub const DEFAULT_PC_PORT: u16 = 54345;

/// 混音模式同时参与的最大路数（P1 MVP）。
pub const MIX_MAX_LANES: usize = 2;

const CHECK_1: &str = "AndroidMic1";
const CHECK_2: &str = "AndroidMic2";

pub struct AudioStream {
    pub buff: PlayoutWriter,
    pub audio_params: AudioProcessParams,
    pub is_window_visible: bool,
}

impl AudioStream {
    pub fn new(
        buff: PlayoutWriter,
        audio_params: AudioProcessParams,
        is_window_visible: bool,
    ) -> Self {
        Self {
            buff,
            audio_params,
            is_window_visible,
        }
    }
}

impl Debug for AudioStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioStream")
            .field("audio_params", &self.audio_params)
            .field("is_window_visible", &self.is_window_visible)
            .finish()
    }
}

#[enum_dispatch]
trait StreamerTrait {
    /// I know it seems weird to have a next method like that, but it is actually the easiest way i found
    /// to handle the multiple async functions of streamers (process, accept) while still receiving command from the app.
    /// This method make them behave like a state machine, always reaching the next state. (init -> accepted -> read data -> read data ...).
    ///
    /// A nice benefit of this pattern is that there is no usage of Atomic what so ever.
    async fn next(&mut self) -> Result<Option<StreamerMsg>, ConnectError>;

    fn reconfigure_stream(&mut self, stream_config: AudioStream);

    /// Update only the window-visibility flag used by the waveform preview,
    /// without rebuilding the audio stream or clearing the process cache.
    fn set_window_visible(&mut self, visible: bool);

    fn status(&self) -> StreamerMsg;

    /// Apply a debounced on-demand demand update. Transports without a control
    /// channel (UDP/USB) ignore this by default; the demand stays always-on.
    fn set_capture_demand(&mut self, _enabled: bool) {}

    /// Mark the local probe source degraded/recovered. Degradation forces
    /// capture on end-to-end (fail-open); transports without a control channel
    /// ignore this by default.
    fn set_capture_degraded(&mut self, _degraded: bool) {}

    /// 更新混音参与设备与每路音量/静音。只调整 mixer lane，不重建音频输出；
    /// 不支持混音的传输层忽略。
    fn set_mix_settings(
        &mut self,
        _clients: Vec<String>,
        _gains: HashMap<String, f32>,
        _mutes: Vec<String>,
    ) {
    }
}
#[allow(clippy::enum_variant_names)]
#[enum_dispatch(StreamerTrait)]
enum Streamer {
    TcpStreamer,
    #[cfg(feature = "adb")]
    AdbStreamer,
    #[cfg(feature = "adb")]
    AutoStreamer,
    UdpStreamer,
    #[cfg(feature = "usb")]
    UsbStreamer,
    DummyStreamer,
}

#[derive(Debug, Error)]
enum ConnectError {
    #[error("can't bind port {0} on the pc: {1}")]
    CantBindPort(u16, io::Error),
    #[error("can't find a local address: {0}")]
    NoLocalAddress(io::Error),
    #[error("accept failed: {0}")]
    CantAccept(io::Error),
    #[error(transparent)]
    WriteError(#[from] WriteError),
    #[cfg(feature = "usb")]
    #[error("no usb device found: {0}")]
    NoUsbDevice(io::Error),
    #[error("no adb device found")]
    NoAdbDevice,
    #[cfg(feature = "usb")]
    #[error("can't open usb handle: {0}")]
    CantOpenUsbHandle(io::Error),
    #[cfg(feature = "usb")]
    #[error("can't load usb device config: {0}")]
    CantLoadUsbConfig(io::Error),
    #[cfg(feature = "usb")]
    #[error("can't claim usb device interface: {0}")]
    CantClaimUsbInterface(io::Error),
    #[cfg(feature = "usb")]
    #[error("can't switch usb device to aoa mode: {0}")]
    CantSwitchUsbAOAMode(io::Error),
    #[error("command failed: {code:?}:{stderr}")]
    AdbStatusCommand { code: Option<i32>, stderr: String },
    #[error("command failed: {0} make sure adb is installed and in your PATH")]
    CommandFailed(io::Error),
    #[error("adb did not answer within {0:?}")]
    AdbTimeout(Duration),
    #[error("Handshake failed: {0} {1}")]
    HandShakeFailed(&'static str, io::Error),
    #[error("Handshake failed: {0}")]
    HandShakeFailed2(String),
}

#[derive(Debug, Error)]
enum WriteError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("BufferOverfilled")]
    BufferOverfilled(usize, usize), // moved, lossed
    #[error(transparent)]
    Deserializer(#[from] DecodeError),
    #[error(transparent)]
    Chunk(#[from] ChunkError),
}

/// Used to simplified futures logic
#[derive(Default)]
struct DummyStreamer;

impl DummyStreamer {
    #[allow(clippy::new_ret_no_self)]
    fn new() -> Streamer {
        Streamer::DummyStreamer(DummyStreamer)
    }
}

impl StreamerTrait for DummyStreamer {
    async fn next(&mut self) -> Result<Option<StreamerMsg>, ConnectError> {
        std::future::pending::<()>().await;
        unreachable!()
    }

    fn reconfigure_stream(&mut self, _config: AudioStream) {}

    fn set_window_visible(&mut self, _visible: bool) {}

    fn status(&self) -> StreamerMsg {
        unreachable!()
    }
}

#[cfg(test)]
mod transport_isolation_tests {
    use std::fs;
    use std::path::PathBuf;

    fn streamer_source(name: &str) -> String {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("streamer");
        fs::read_to_string(root.join(name)).expect("streamer source readable")
    }

    #[test]
    fn udp_and_usb_never_reference_capture_protocol() {
        // The on-demand control channel exists only on TCP/ADB. UDP and USB
        // must neither construct nor send any Capture envelope, and must not
        // override the no-op demand hook.
        for name in ["udp_streamer.rs", "usb_streamer.rs"] {
            let text = streamer_source(name);
            for banned in [
                "CaptureEnvelope",
                "CaptureHello",
                "CaptureControl",
                "CaptureHelloAck",
                "set_capture_demand",
                "set_capture_degraded",
            ] {
                assert!(!text.contains(banned), "{name} must not reference {banned}");
            }
        }
    }
}

impl AudioPacketMessage {
    fn to_wave_data(buffer: &[f32], sample_rate: u32) -> Vec<(f32, f32)> {
        const DEFAULT_WINDOW_DURATION_MS: f32 = 10.0; // 10ms window
        let window_size = ((sample_rate as f32 * DEFAULT_WINDOW_DURATION_MS) / 1000.0) as usize;

        // packets can be shorter than a window
        buffer
            .chunks(window_size.max(1))
            .map(|window| {
                let max = window.iter().fold(f32::MIN, |acc, &x| acc.max(x));
                let min = window.iter().fold(f32::MAX, |acc, &x| acc.min(x));
                (max, min)
            })
            .collect()
    }

    fn sub_packets(&self, samples: usize) -> Vec<Self> {
        let mut packets = Vec::new();
        let channel_count = self.channel_count as usize;
        let audio_format = AudioFormat::from_android_format(self.audio_format).unwrap();

        // calculate the size of each packet
        let packet_size = audio_format.sample_size() * channel_count * samples;

        // split the buffer into packets of the specified size
        for chunk in self.buffer.chunks(packet_size) {
            let mut packet = self.clone();
            packet.buffer = chunk.to_vec();
            packets.push(packet);
        }

        packets
    }
}
