use std::{collections::HashMap, fmt::Display, net::IpAddr, str::FromStr, time::Duration};

use clap::Parser;
use light_enum::Values;
use local_ip_address::local_ip;
use serde::{Deserialize, Serialize};

use crate::on_demand::OnDemandCaptureConfig;
use crate::{fl, streamer::DEFAULT_PC_PORT};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub connection_mode: ConnectionMode,
    pub ip: Option<IpAddr>,
    pub port: u16,
    pub audio_format: AudioFormat,
    pub channel_count: ChannelCount,
    pub sample_rate: SampleRate,
    pub device_id: Option<String>,
    pub start_at_login: bool,
    pub start_minimized: bool,
    pub auto_connect: bool,
    pub denoise: bool,
    pub denoise_kind: DenoiseKind,
    /// range: [-100, 0]
    pub speex_noise_suppress: i32,
    pub speex_vad_enabled: bool,
    /// range: [0, 100]
    pub speex_vad_threshold: u32,
    pub speex_agc_enabled: bool,
    /// range: [8000, 65535]
    pub speex_agc_target: u32,
    pub speex_dereverb_enabled: bool,
    /// range: [0.0, 1.0]
    pub speex_dereverb_level: f32,
    pub theme: AppTheme,
    pub amplify: bool,
    pub amplify_value: f32,
    pub post_effect: AudioEffect,
    /// least audio kept in the playout buffer to absorb network jitter, in ms
    pub target_latency_ms: u32,
    /// TCP keepalive parameters used by the TCP and ADB streamers
    #[serde(default)]
    pub tcp_keepalive: TcpKeepaliveConfig,

    /// On-demand capture settings. Old configs without this section load with
    /// the section's defaults via `#[serde(default)]`.
    #[serde(default)]
    pub on_demand_capture: OnDemandCaptureConfig,

    /// 目标手机锁定。空列表保持现有的“任意手机”行为。
    #[serde(default)]
    pub connection_target: ConnectionTargetConfig,

    /// 多路混音（实验）。开启后所有支持时间戳的在线手机会同时参与输出，
    /// 直到达到混音路数上限；关闭时保持单活跃 hot standby。
    #[serde(default)]
    pub mix_mode: bool,

    /// 用户显式勾选参与混音的客户端 `client_id`，按勾选顺序决定混音顺序。
    /// 空列表表示自动选择（按目标优先级 / 先到先得）。
    #[serde(default)]
    pub mix_clients: Vec<String>,

    /// 每路混音增益（`client_id -> gain`），缺省 1.0。
    #[serde(default)]
    pub mix_gains: HashMap<String, f32>,

    /// 静音的 `client_id` 集合。
    #[serde(default)]
    pub mix_mutes: Vec<String>,
}

/// 连接目标配置。
///
/// `preferred` 是有序候选，支持三种写法：
/// - `adb:<serial>`：USB 调试序列号
/// - `lan:<ip>`：局域网地址
/// - `id:<uuid>`：手机持久化的 client_id（USB / LAN 均可匹配）
///
/// 旧配置没有这个段时，`preferred` 为空、`fallback_any = true`，行为与之前的
/// “谁先连上谁用”完全一致。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectionTargetConfig {
    pub preferred: Vec<String>,
    /// 目标都不在线时，是否允许其他手机接入。
    pub fallback_any: bool,
    /// 最近连接过的 LAN 客户端地址，供 UI 选择目标，不参与匹配优先级。
    pub recent_lan: Vec<IpAddr>,
    /// 运行时学到的 `adb serial -> client_id` 绑定。
    ///
    /// 用户只配置了 `adb:<serial>` 时，目标手机拔线后从 LAN 连回来的
    /// `client_id` 仍能命中同一个目标；不写回配置文件。
    #[serde(skip)]
    pub bound_client_ids: HashMap<String, String>,
    /// 运行时学到的“目标手机 client_id”。
    ///
    /// 目标手机换一条路径（LAN ↔ USB）后，物理地址对不上，但 `client_id`
    /// 不变；任何以目标身份接入过的手机都记在这里，重连仍命中。不写回配置。
    #[serde(skip)]
    pub bound_target_ids: Vec<String>,
}

impl Default for ConnectionTargetConfig {
    fn default() -> Self {
        Self {
            preferred: Vec::new(),
            fallback_any: true,
            recent_lan: Vec::new(),
            bound_client_ids: HashMap::new(),
            bound_target_ids: Vec::new(),
        }
    }
}

impl ConnectionTargetConfig {
    pub fn is_empty(&self) -> bool {
        self.preferred.is_empty()
    }

    /// 解析后的候选列表；无法解析的条目被忽略，避免手改 TOML 让整个配置失效。
    pub fn specs(&self) -> Vec<TargetSpec> {
        self.preferred
            .iter()
            .filter_map(|raw| raw.parse().ok())
            .collect()
    }

    /// 是否需要为有线设备建立 tunnel。只有显式写了 `adb:` 目标才建；
    /// 只锁定 LAN / client_id 时，插拔 USB 不得影响正在工作的 LAN 流。
    pub fn wants_wired_tunnel(&self) -> bool {
        self.is_empty()
            || self
                .specs()
                .iter()
                .any(|spec| matches!(spec, TargetSpec::Adb(_)))
    }

    /// 在给定候选里挑出应建立 tunnel 的 serial。返回 `None` 表示不建任何 tunnel。
    ///
    /// 多连接：每台有线设备都建独立 tunnel（端口由 `ReversePortMap` 分配），
    /// 非目标设备留在线上当 standby，因此这里不再按目标收窄。只锁 LAN 时
    /// 仍然一台都不建，避免插拔 USB 影响正在工作的 Wi-Fi 流。
    pub fn wired_tunnel_candidates(&self, wired: &[String]) -> Option<Vec<String>> {
        if wired.is_empty() || !self.wants_wired_tunnel() {
            return None;
        }
        Some(wired.to_vec())
    }

    /// 手动 ADB 模式下要建立 tunnel 的 serial 列表。
    ///
    /// - 未配置目标：所有设备（保持旧行为）
    /// - 配了 `adb:`：只保留命中的 serial
    /// - 只配了 `id:`：无法预知 serial，全部建 tunnel，交给 ClientHello 过滤
    /// - 只配了 `lan:`：手动 ADB 与目标不匹配，不建 tunnel
    pub fn adb_serials_to_tunnel(&self, devices: &[String]) -> Vec<String> {
        if self.is_empty() {
            return devices.to_vec();
        }

        let specs = self.specs();
        let adb_serials: Vec<&str> = specs
            .iter()
            .filter_map(|spec| match spec {
                TargetSpec::Adb(serial) => Some(serial.as_str()),
                _ => None,
            })
            .collect();
        if !adb_serials.is_empty() {
            return devices
                .iter()
                .filter(|serial| adb_serials.iter().any(|target| target == serial))
                .cloned()
                .collect();
        }
        if specs
            .iter()
            .any(|spec| matches!(spec, TargetSpec::ClientId(_)))
        {
            return devices.to_vec();
        }
        Vec::new()
    }

    /// 记录 `adb serial` 与该手机 `client_id` 的绑定。
    ///
    /// 只作用于当前进程：配置里仍保留用户选择的 `adb:<serial>`，但同一台
    /// 手机之后从 LAN 连回来时也能被识别为目标，而不是当成“其他手机”拒绝。
    pub fn bind_client_id(&mut self, serial: &str, client_id: &str) {
        if !serial.is_empty() && !client_id.is_empty() {
            self.bound_client_ids
                .insert(serial.to_string(), client_id.to_string());
        }
    }

    /// 记录一台已确认是目标的手机 `client_id`，供换路径后继续命中。
    pub fn bind_target_client(&mut self, client_id: &str) {
        if !client_id.is_empty() && !self.bound_target_ids.iter().any(|id| id == client_id) {
            self.bound_target_ids.push(client_id.to_string());
        }
    }

    /// 记录最近连接过的 LAN 地址，供设置页列表使用。
    pub fn remember_lan(&mut self, ip: IpAddr) {
        const MAX_RECENT_LAN: usize = 5;
        self.recent_lan.retain(|known| *known != ip);
        self.recent_lan.insert(0, ip);
        self.recent_lan.truncate(MAX_RECENT_LAN);
    }
}

/// 一条目标候选。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetSpec {
    Adb(String),
    Lan(IpAddr),
    ClientId(String),
}

impl FromStr for TargetSpec {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let raw = raw.trim();
        let (kind, value) = raw
            .split_once(':')
            .ok_or_else(|| format!("missing target kind in {raw:?}"))?;
        let value = value.trim();
        if value.is_empty() {
            return Err(format!("empty target value in {raw:?}"));
        }

        match kind.trim().to_ascii_lowercase().as_str() {
            "adb" => Ok(TargetSpec::Adb(value.to_string())),
            "lan" => value
                .parse::<IpAddr>()
                .map(TargetSpec::Lan)
                .map_err(|e| format!("invalid LAN address {value:?}: {e}")),
            "id" => Ok(TargetSpec::ClientId(value.to_string())),
            other => Err(format!("unknown target kind {other:?}")),
        }
    }
}

impl Display for TargetSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TargetSpec::Adb(serial) => write!(f, "adb:{serial}"),
            TargetSpec::Lan(ip) => write!(f, "lan:{ip}"),
            TargetSpec::ClientId(id) => write!(f, "id:{id}"),
        }
    }
}

/// 连接对端能提供的物理身份。
#[derive(Debug, Clone, Copy, Default)]
pub struct TargetPeer<'a> {
    /// 手机在 ClientHello 里上报的持久化 UUID。
    pub client_id: Option<&'a str>,
    /// loopback 连接对应的当前 adb serial（只有唯一 tunnel 时才有值）。
    pub serial: Option<&'a str>,
    /// 非 loopback 的对端地址。
    pub lan_ip: Option<IpAddr>,
}

impl TargetSpec {
    fn matches(&self, peer: TargetPeer<'_>, bound_ids: &HashMap<String, String>) -> bool {
        match self {
            TargetSpec::Adb(serial) => {
                peer.serial == Some(serial.as_str())
                    || peer
                        .client_id
                        .is_some_and(|id| bound_ids.get(serial).is_some_and(|bound| bound == id))
            }
            TargetSpec::Lan(ip) => peer.lan_ip == Some(*ip),
            TargetSpec::ClientId(id) => peer.client_id == Some(id.as_str()),
        }
    }
}

/// 目标匹配结果。`rank` 是命中的第一条候选的下标，越小越优先。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetMatch {
    pub rank: Option<usize>,
    pub matched_by: Option<String>,
    pub is_target: bool,
}

impl ConnectionTargetConfig {
    pub fn match_peer(&self, peer: TargetPeer<'_>) -> TargetMatch {
        if self.is_empty() {
            return TargetMatch {
                rank: None,
                matched_by: None,
                is_target: true,
            };
        }

        for (rank, raw) in self.preferred.iter().enumerate() {
            if let Ok(spec) = raw.parse::<TargetSpec>()
                && spec.matches(peer, &self.bound_client_ids)
            {
                return TargetMatch {
                    rank: Some(rank),
                    matched_by: Some(spec.to_string()),
                    is_target: true,
                };
            }
        }

        // 目标手机换路径：物理地址不再命中，但之前确认过的 client_id 仍然有效。
        if let Some(client_id) = peer.client_id
            && self.bound_target_ids.iter().any(|id| id == client_id)
        {
            return TargetMatch {
                rank: Some(0),
                matched_by: Some(format!("id:{client_id}")),
                is_target: true,
            };
        }

        TargetMatch {
            rank: None,
            matched_by: None,
            is_target: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TcpKeepaliveConfig {
    /// idle time before the first keepalive probe, in seconds
    pub time_secs: u64,
    /// interval between keepalive probes, in seconds
    pub interval_secs: u64,
    /// number of unanswered probes before the connection is declared dead
    pub retries: u32,
}

impl Default for TcpKeepaliveConfig {
    fn default() -> Self {
        Self {
            time_secs: 10,
            interval_secs: 2,
            retries: 5,
        }
    }
}

impl TcpKeepaliveConfig {
    /// Values below one are clamped: a zero keepalive interval is not useful
    /// and can be rejected by the platform socket layer.
    pub fn time_duration(&self) -> Duration {
        Duration::from_secs(self.time_secs.max(1))
    }

    pub fn interval_duration(&self) -> Duration {
        Duration::from_secs(self.interval_secs.max(1))
    }

    pub fn retry_count(&self) -> u32 {
        self.retries.max(1)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Values, PartialEq, Eq)]
pub enum AudioEffect {
    NoEffect,
    // Environment effects:
    Echo,
    ReverbIntimate,
    ReverbSpatious,
    Spaceship,
    Underwater,
    // Character effects:
    PitchUp,
    PitchDown,
    Demon,
    Walkie,
    Popstar,
    Robot,
}

impl Display for AudioEffect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let str = match self {
            AudioEffect::NoEffect => "No Effect",
            AudioEffect::Echo => "Mountain",
            AudioEffect::ReverbIntimate => "Empty Room",
            AudioEffect::ReverbSpatious => "Concert Hall",
            AudioEffect::Spaceship => "Spaceship",
            AudioEffect::Underwater => "Underwater",
            AudioEffect::PitchUp => "Chipmunk",
            AudioEffect::PitchDown => "Giant",
            AudioEffect::Demon => "Demon",
            AudioEffect::Walkie => "Walkie-Talkie",
            AudioEffect::Popstar => "Pop Star",
            AudioEffect::Robot => "Robot",
        };

        write!(f, "{}", str)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, Values, PartialEq)]
pub enum DenoiseKind {
    #[default]
    Rnnoise,
    Speexdsp,
}

impl Display for DenoiseKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let str = match self {
            DenoiseKind::Rnnoise => "RNNoise",
            DenoiseKind::Speexdsp => "Speexdsp",
        };

        write!(f, "{}", str)
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            connection_mode: Default::default(),
            ip: None,
            port: DEFAULT_PC_PORT,
            audio_format: Default::default(),
            channel_count: Default::default(),
            sample_rate: Default::default(),
            device_id: None,
            start_at_login: false,
            auto_connect: false,
            denoise: false,
            denoise_kind: Default::default(),
            theme: Default::default(),
            amplify: false,
            amplify_value: 2.0,
            speex_noise_suppress: -30,
            speex_vad_enabled: false,
            speex_vad_threshold: 80,
            speex_agc_enabled: false,
            speex_agc_target: 8000,
            speex_dereverb_enabled: false,
            speex_dereverb_level: 0.5,
            post_effect: AudioEffect::NoEffect,
            start_minimized: false,
            target_latency_ms: 30,
            tcp_keepalive: Default::default(),
            on_demand_capture: Default::default(),
            connection_target: Default::default(),
            mix_mode: false,
            mix_clients: Vec::new(),
            mix_gains: HashMap::new(),
            mix_mutes: Vec::new(),
        }
    }
}

impl Config {
    pub fn reset_denoise_settings(&mut self) {
        self.speex_noise_suppress = -30;
        self.speex_vad_enabled = false;
        self.speex_vad_threshold = 80;
        self.speex_agc_enabled = false;
        self.speex_agc_target = 8000;
        self.speex_dereverb_enabled = false;
        self.speex_dereverb_level = 0.5;
    }

    pub fn ip_or_default(&self) -> Option<IpAddr> {
        self.ip.or(local_ip().ok())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Values)]
pub enum AppTheme {
    System,
    Light,
    Dark,
    HighContrastDark,
    HighContrastLight,
}

impl Default for AppTheme {
    fn default() -> Self {
        if cfg!(target_os = "linux") {
            AppTheme::Dark
        } else {
            AppTheme::System
        }
    }
}

impl Display for AppTheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let str = match self {
            AppTheme::System => fl!("system_theme"),
            AppTheme::Dark => fl!("dark_theme"),
            AppTheme::Light => fl!("light_theme"),
            AppTheme::HighContrastDark => fl!("hight_contrast_dark_theme"),
            AppTheme::HighContrastLight => fl!("hight_contrast_light_theme"),
        };
        write!(f, "{}", str)
    }
}

#[derive(Parser, Debug)]
#[clap(author = "wiiznokes", version, about = "AndroidMic", long_about = None)]
pub struct Args {
    #[arg(short, long, help = "example: -i 192.168.1.79")]
    pub ip: Option<IpAddr>,

    #[arg(
        short = 'm',
        long = "mode",
        id = "connection mode",
        help = "UDP or TCP"
    )]
    pub connection_mode: Option<ConnectionMode>,

    #[arg(short = 'd', long = "device", id = "output device")]
    pub output_device: Option<String>,

    #[arg(
        short = 'f',
        long = "format",
        id = "audio format",
        help = "i16, f32, ..."
    )]
    pub audio_format: Option<AudioFormat>,

    #[arg(short = 'c', long = "channel", id = "channel count", help = "1 or 2")]
    pub channel_count: Option<ChannelCount>,

    #[arg(
        short = 's',
        long = "sample",
        id = "sample rate",
        help = "16000, 44100, ..."
    )]
    pub sample_rate: Option<SampleRate>,

    #[arg(
        long = "info",
        id = "supported audio config",
        help = "show supported audio config",
        default_value_t = false
    )]
    pub show_supported_audio_config: bool,

    #[arg(long, hide = true, default_value_t = false)]
    pub launched_automatically: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::Display, strum::EnumString, Serialize)]
#[strum(ascii_case_insensitive)]
pub enum ConnectionMode {
    Tcp,
    Udp,
    #[cfg(feature = "adb")]
    Adb,
    #[cfg(feature = "usb")]
    Usb,
    /// Pick the transport from the live plug state: a wired `adb` device gets
    /// the loopback tunnel, everything else arrives over the LAN, on one
    /// wildcard listener.
    #[cfg(feature = "adb")]
    Auto,
}

impl Default for ConnectionMode {
    fn default() -> Self {
        // New configs start on the plug-and-play path; existing configs keep
        // their stored value because `Config` is deserialized field by field.
        #[cfg(feature = "adb")]
        {
            ConnectionMode::Auto
        }
        #[cfg(not(feature = "adb"))]
        {
            ConnectionMode::Tcp
        }
    }
}

impl<'de> Deserialize<'de> for ConnectionMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // An unknown value (a mode written by a newer build, or a hand-edited
        // TOML) must not fail the whole config: `zconf` replaces the entire
        // file with defaults when any field fails to parse.
        let raw = String::deserialize(deserializer)?;
        let mode: ConnectionMode = raw.parse().unwrap_or_default();
        Ok(mode)
    }
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    Default,
    Values,
    strum::EnumString,
    serde_with::DeserializeFromStr,
    Serialize,
)]
#[strum(ascii_case_insensitive)]
pub enum ChannelCount {
    #[default]
    #[strum(serialize = "Mono", serialize = "mono", serialize = "1")]
    Mono,
    #[strum(serialize = "Stereo", serialize = "stereo", serialize = "2")]
    Stereo,
}

impl Display for ChannelCount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let str = match self {
            ChannelCount::Mono => fl!("mono"),
            ChannelCount::Stereo => fl!("stereo"),
        };
        write!(f, "{}", str)
    }
}

impl ChannelCount {
    pub fn to_number(&self) -> u16 {
        match self {
            ChannelCount::Mono => 1,
            ChannelCount::Stereo => 2,
        }
    }

    pub fn from_number(value: u16) -> Option<Self> {
        match value {
            1 => Some(ChannelCount::Mono),
            2 => Some(ChannelCount::Stereo),
            _ => None,
        }
    }
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    Default,
    Values,
    strum::Display,
    strum::EnumString,
    serde_with::SerializeDisplay,
    serde_with::DeserializeFromStr,
)]
pub enum AudioFormat {
    #[strum(serialize = "u8")]
    U8,
    #[default]
    #[strum(serialize = "i16")]
    I16,
    #[strum(serialize = "i24")]
    I24,
    #[strum(serialize = "i32")]
    I32,
    #[strum(serialize = "f32")]
    F32,
}

impl AudioFormat {
    pub fn sample_size(&self) -> usize {
        match self {
            AudioFormat::U8 => 1,
            AudioFormat::I16 => 2,
            AudioFormat::I24 => 3,
            AudioFormat::I32 => 4,
            AudioFormat::F32 => 4,
        }
    }

    pub fn from_android_format(format: u32) -> Option<Self> {
        match format {
            3 => Some(AudioFormat::U8),
            2 => Some(AudioFormat::I16),
            21 => Some(AudioFormat::I24),
            22 => Some(AudioFormat::I32),
            4 => Some(AudioFormat::F32),
            _ => None,
        }
    }

    pub fn from_cpal_format(format: cpal::SampleFormat) -> Option<Self> {
        // no i24 in cpal ?
        match format {
            cpal::SampleFormat::U8 => Some(AudioFormat::U8),
            cpal::SampleFormat::I16 => Some(AudioFormat::I16),
            cpal::SampleFormat::I32 => Some(AudioFormat::I32),
            cpal::SampleFormat::F32 => Some(AudioFormat::F32),
            _ => None,
        }
    }
}

impl PartialEq<cpal::SampleFormat> for AudioFormat {
    fn eq(&self, other: &cpal::SampleFormat) -> bool {
        match self {
            AudioFormat::U8 => *other == cpal::SampleFormat::U8,
            AudioFormat::I16 => *other == cpal::SampleFormat::I16,
            AudioFormat::I32 => *other == cpal::SampleFormat::I32,
            AudioFormat::I24 => *other == cpal::SampleFormat::F32,
            AudioFormat::F32 => *other == cpal::SampleFormat::F32,
        }
    }
}

#[derive(
    Debug,
    Clone,
    PartialEq,
    Default,
    Values,
    strum::Display,
    strum::EnumString,
    serde_with::SerializeDisplay,
    serde_with::DeserializeFromStr,
)]
pub enum SampleRate {
    #[strum(serialize = "8000")]
    S8000,
    #[strum(serialize = "11025")]
    S11025,
    #[strum(serialize = "16000")]
    S16000,
    #[strum(serialize = "22050")]
    S22050,
    #[default]
    #[strum(serialize = "44100")]
    S44100,
    #[strum(serialize = "48000")]
    S48000,
    #[strum(serialize = "88200")]
    S88200,
    #[strum(serialize = "96600")]
    S96600,
    #[strum(serialize = "176400")]
    S176400,
    #[strum(serialize = "192000")]
    S192000,
    #[strum(serialize = "352800")]
    S352800,
    #[strum(serialize = "384000")]
    S384000,
}

impl SampleRate {
    pub fn to_number(&self) -> u32 {
        self.to_string().parse().unwrap()
    }

    pub fn from_number(value: u32) -> Option<Self> {
        match value {
            8000 => Some(SampleRate::S8000),
            11025 => Some(SampleRate::S11025),
            16000 => Some(SampleRate::S16000),
            22050 => Some(SampleRate::S22050),
            44100 => Some(SampleRate::S44100),
            48000 => Some(SampleRate::S48000),
            88200 => Some(SampleRate::S88200),
            96600 => Some(SampleRate::S96600),
            176400 => Some(SampleRate::S176400),
            192000 => Some(SampleRate::S192000),
            352800 => Some(SampleRate::S352800),
            384000 => Some(SampleRate::S384000),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NetworkAdapter {
    pub name: String,
    pub ip: IpAddr,
}

impl Display for NetworkAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.name, self.ip)
    }
}

#[cfg(test)]
mod tcp_keepalive_tests {
    use super::*;

    #[test]
    fn keepalive_defaults_match_legacy_values() {
        let keepalive = TcpKeepaliveConfig::default();

        assert_eq!(keepalive.time_secs, 10);
        assert_eq!(keepalive.interval_secs, 2);
        assert_eq!(keepalive.retries, 5);
        assert_eq!(keepalive.time_duration(), Duration::from_secs(10));
        assert_eq!(keepalive.interval_duration(), Duration::from_secs(2));
        assert_eq!(keepalive.retry_count(), 5);
    }

    #[test]
    fn keepalive_values_are_clamped_to_one() {
        let keepalive = TcpKeepaliveConfig {
            time_secs: 0,
            interval_secs: 0,
            retries: 0,
        };

        assert_eq!(keepalive.time_duration(), Duration::from_secs(1));
        assert_eq!(keepalive.interval_duration(), Duration::from_secs(1));
        assert_eq!(keepalive.retry_count(), 1);
    }

    #[test]
    fn config_default_uses_keepalive_defaults() {
        assert_eq!(
            Config::default().tcp_keepalive,
            TcpKeepaliveConfig::default()
        );
    }

    fn write_temp_config(label: &str, contents: &str) -> std::path::PathBuf {
        // Tests run in parallel threads inside one process: the filename must
        // carry a per-test discriminator, otherwise two cases clobber the same
        // temp file and read each other's contents.
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "android_mic_config_test_{}_{}_{n}.toml",
            std::process::id(),
            label
        ));
        std::fs::write(&path, contents).expect("write temp config");
        path
    }

    #[test]
    fn legacy_config_without_on_demand_section_loads_with_defaults() {
        // A pre-on-demand TOML file must still deserialize: the missing
        // `[on_demand_capture]` section falls back to its serde defaults.
        let path = write_temp_config("legacy", "port = 54345\ntarget_latency_ms = 30\n");
        let manager: zconf::ConfigManager<Config> = zconf::ConfigManager::new(&path);

        assert!(manager.data().on_demand_capture.enabled);
        assert!(manager.data().on_demand_capture.endpoint_id.is_empty());

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn on_demand_section_values_are_parsed() {
        let contents = r#"
port = 54345

[on_demand_capture]
enabled = false
endpoint_id = "Whisper Cable"
"#;
        let path = write_temp_config("section", contents);
        let manager: zconf::ConfigManager<Config> = zconf::ConfigManager::new(&path);

        assert!(!manager.data().on_demand_capture.enabled);
        assert_eq!(
            manager.data().on_demand_capture.endpoint_id,
            "Whisper Cable"
        );

        let _ = std::fs::remove_file(path);
    }

    #[cfg(feature = "adb")]
    #[test]
    fn auto_mode_is_persisted_and_reloaded() {
        let contents = "connection_mode = \"Auto\"\nport = 54345\n";
        let path = write_temp_config("auto-mode", contents);
        let manager: zconf::ConfigManager<Config> = zconf::ConfigManager::new(&path);

        assert_eq!(manager.data().connection_mode, ConnectionMode::Auto);

        let _ = std::fs::remove_file(path);
    }

    #[cfg(feature = "adb")]
    #[test]
    fn auto_mode_is_case_insensitive_on_load() {
        let contents = "connection_mode = \"aUtO\"\n";
        let path = write_temp_config("auto-mode-case", contents);
        let manager: zconf::ConfigManager<Config> = zconf::ConfigManager::new(&path);

        assert_eq!(manager.data().connection_mode, ConnectionMode::Auto);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn unknown_mode_keeps_the_rest_of_the_config() {
        // A mode written by a newer build (or a hand-edited TOML) must not make
        // `zconf` replace the whole file with defaults: every other setting has
        // to survive an unparsable enum value.
        let contents = "connection_mode = \"Carrier Pigeon\"\nport = 50000\n";
        let path = write_temp_config("unknown-mode", contents);
        let manager: zconf::ConfigManager<Config> = zconf::ConfigManager::new(&path);

        assert_eq!(manager.data().connection_mode, ConnectionMode::default());
        assert_eq!(manager.data().port, 50000);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn existing_manual_modes_still_parse() {
        for (raw, expected) in [
            ("Tcp", ConnectionMode::Tcp),
            ("Udp", ConnectionMode::Udp),
            #[cfg(feature = "adb")]
            ("Adb", ConnectionMode::Adb),
            #[cfg(feature = "usb")]
            ("Usb", ConnectionMode::Usb),
        ] {
            let contents = format!("connection_mode = \"{raw}\"\n");
            let path = write_temp_config("legacy-mode", &contents);
            let manager: zconf::ConfigManager<Config> = zconf::ConfigManager::new(&path);

            assert_eq!(manager.data().connection_mode, expected, "mode {raw}");

            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn connection_target_defaults_keep_legacy_behavior() {
        let target = ConnectionTargetConfig::default();

        assert!(target.is_empty());
        assert!(target.fallback_any);
        assert!(target.wants_wired_tunnel());
        // No configured target: every wired device gets its own tunnel.
        assert_eq!(
            target.wired_tunnel_candidates(&["a".into(), "b".into()]),
            Some(vec!["a".into(), "b".into()])
        );
    }

    #[test]
    fn target_specs_parse_supported_kinds() {
        assert_eq!(
            "adb:9e779dea".parse(),
            Ok(TargetSpec::Adb("9e779dea".into()))
        );
        assert_eq!(
            "lan:192.168.3.26".parse(),
            Ok(TargetSpec::Lan("192.168.3.26".parse().unwrap()))
        );
        assert_eq!(
            "id:abc-123".parse(),
            Ok(TargetSpec::ClientId("abc-123".into()))
        );

        assert!("9e779dea".parse::<TargetSpec>().is_err());
        assert!("adb:".parse::<TargetSpec>().is_err());
        assert!("lan:not-an-ip".parse::<TargetSpec>().is_err());
        assert!("usb:123".parse::<TargetSpec>().is_err());
    }

    #[test]
    fn target_matching_prefers_first_listed_candidate() {
        let target = ConnectionTargetConfig {
            preferred: vec![
                "lan:192.168.3.26".into(),
                "adb:9e779dea".into(),
                "id:phone-a".into(),
            ],
            ..Default::default()
        };

        let lan_match = target.match_peer(TargetPeer {
            lan_ip: Some("192.168.3.26".parse().unwrap()),
            ..Default::default()
        });
        assert!(lan_match.is_target);
        assert_eq!(lan_match.rank, Some(0));

        let adb_match = target.match_peer(TargetPeer {
            serial: Some("9e779dea"),
            ..Default::default()
        });
        assert!(adb_match.is_target);
        assert_eq!(adb_match.rank, Some(1));

        let id_match = target.match_peer(TargetPeer {
            client_id: Some("phone-a"),
            ..Default::default()
        });
        assert!(id_match.is_target);
        assert_eq!(id_match.rank, Some(2));

        let other = target.match_peer(TargetPeer {
            client_id: Some("phone-b"),
            lan_ip: Some("192.168.3.99".parse().unwrap()),
            ..Default::default()
        });
        assert!(!other.is_target);
        assert_eq!(other.rank, None);
    }

    #[test]
    fn adb_target_accepts_its_bound_client_over_lan() {
        let mut target = ConnectionTargetConfig {
            preferred: vec!["adb:9e779dea".into()],
            fallback_any: false,
            ..Default::default()
        };
        let lan_peer = TargetPeer {
            client_id: Some("phone-a"),
            lan_ip: Some("192.168.3.19".parse().unwrap()),
            serial: None,
        };

        // 还没学到绑定时，LAN 连接无法证明自己是目标。
        assert!(!target.match_peer(lan_peer).is_target);

        target.bind_client_id("9e779dea", "phone-a");
        let matched = target.match_peer(lan_peer);
        assert!(matched.is_target);
        assert_eq!(matched.matched_by.as_deref(), Some("adb:9e779dea"));

        // 别的手机不能借用这个绑定。
        assert!(
            !target
                .match_peer(TargetPeer {
                    client_id: Some("phone-b"),
                    lan_ip: Some("192.168.3.20".parse().unwrap()),
                    ..Default::default()
                })
                .is_target
        );
    }

    #[test]
    fn empty_target_matches_every_peer() {
        let target = ConnectionTargetConfig::default();
        let matched = target.match_peer(TargetPeer {
            client_id: Some("anything"),
            ..Default::default()
        });

        assert!(matched.is_target);
        assert_eq!(matched.rank, None);
    }

    #[test]
    fn lan_only_target_never_builds_a_wired_tunnel() {
        let target = ConnectionTargetConfig {
            preferred: vec!["lan:192.168.3.26".into()],
            fallback_any: true,
            ..Default::default()
        };

        assert!(!target.wants_wired_tunnel());
        assert_eq!(target.wired_tunnel_candidates(&["9e779dea".into()]), None);
    }

    #[test]
    fn missing_adb_target_still_tunnels_every_wired_device() {
        // 多连接：目标之外的有线设备也要留在线上当 standby，因此照样建 tunnel。
        let strict = ConnectionTargetConfig {
            preferred: vec!["adb:aaaa".into()],
            fallback_any: false,
            ..Default::default()
        };
        assert_eq!(
            strict.wired_tunnel_candidates(&["bbbb".into()]),
            Some(vec!["bbbb".into()])
        );

        let relaxed = ConnectionTargetConfig {
            fallback_any: true,
            ..strict.clone()
        };
        assert_eq!(
            relaxed.wired_tunnel_candidates(&["bbbb".into()]),
            Some(vec!["bbbb".into()])
        );
    }

    #[test]
    fn adb_target_tunnels_every_wired_serial() {
        let target = ConnectionTargetConfig {
            preferred: vec!["adb:bbbb".into()],
            fallback_any: false,
            ..Default::default()
        };

        assert_eq!(
            target.wired_tunnel_candidates(&["aaaa".into(), "bbbb".into()]),
            Some(vec!["aaaa".into(), "bbbb".into()])
        );
    }

    #[test]
    fn target_client_id_survives_a_path_change() {
        // `lan:` 目标先经 Wi-Fi 命中，之后同一台手机走 USB：物理地址对不上，
        // 但运行时学到的 client_id 仍然命中。
        let mut target = ConnectionTargetConfig {
            preferred: vec!["lan:192.168.3.19".into()],
            fallback_any: false,
            ..Default::default()
        };
        let lan_peer = TargetPeer {
            client_id: Some("phone-a"),
            lan_ip: Some("192.168.3.19".parse().unwrap()),
            serial: None,
        };
        assert!(target.match_peer(lan_peer).is_target);
        target.bind_target_client("phone-a");

        let usb_peer = TargetPeer {
            client_id: Some("phone-a"),
            lan_ip: None,
            serial: Some("9e779dea"),
        };
        let matched = target.match_peer(usb_peer);
        assert!(matched.is_target);
        assert_eq!(matched.matched_by.as_deref(), Some("id:phone-a"));

        // 别的手机不能借用这个身份。
        assert!(
            !target
                .match_peer(TargetPeer {
                    client_id: Some("phone-b"),
                    serial: Some("392QBFDR222L5"),
                    ..Default::default()
                })
                .is_target
        );
    }

    #[test]
    fn recent_lan_is_deduplicated_and_bounded() {
        let mut target = ConnectionTargetConfig::default();
        for i in 1..=7 {
            target.remember_lan(format!("192.168.3.{i}").parse().unwrap());
        }
        target.remember_lan("192.168.3.3".parse().unwrap());

        assert_eq!(target.recent_lan.len(), 5);
        assert_eq!(
            target.recent_lan[0],
            "192.168.3.3".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn legacy_config_without_connection_target_loads_with_defaults() {
        let contents = "port = 54345\n";
        let path = write_temp_config("target-legacy", contents);
        let manager: zconf::ConfigManager<Config> = zconf::ConfigManager::new(&path);

        assert!(manager.data().connection_target.is_empty());
        assert!(manager.data().connection_target.fallback_any);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn connection_target_section_is_parsed() {
        let contents = r#"
[connection_target]
preferred = ["adb:9e779dea", "lan:192.168.3.26"]
fallback_any = false
recent_lan = ["192.168.3.40"]
"#;
        let path = write_temp_config("target-section", contents);
        let manager: zconf::ConfigManager<Config> = zconf::ConfigManager::new(&path);

        assert_eq!(
            manager.data().connection_target.preferred,
            vec!["adb:9e779dea".to_string(), "lan:192.168.3.26".to_string()]
        );
        assert!(!manager.data().connection_target.fallback_any);
        assert_eq!(manager.data().connection_target.recent_lan.len(), 1);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn first_run_writes_default_on_demand_section_to_disk() {
        // A brand-new config directory has no TOML yet. Persisting the loaded
        // defaults once must write the `[on_demand_capture]` section
        // (`enabled = true`, `endpoint_id = ""`) to disk; reloading the file
        // keeps those defaults.
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "android_mic_config_firstrun_{}_{n}.toml",
            std::process::id()
        ));
        assert!(!path.exists());

        let mut manager: zconf::ConfigManager<Config> = zconf::ConfigManager::new(&path);
        manager.update(|_| {});

        let text = std::fs::read_to_string(&path).expect("first-run config written");
        assert!(text.contains("[on_demand_capture]"));
        assert!(text.contains("enabled = true"));
        assert!(text.contains("endpoint_id = \"\""));

        let reloaded: zconf::ConfigManager<Config> = zconf::ConfigManager::new(&path);
        assert!(reloaded.data().on_demand_capture.enabled);
        assert!(reloaded.data().on_demand_capture.endpoint_id.is_empty());

        let _ = std::fs::remove_file(path);
    }
}
