use std::{fmt::Display, net::IpAddr, path::PathBuf};

use super::app::AudioDevice;
use super::tray::SystemTrayMsg;
use crate::{
    config::{
        AppTheme, AudioEffect, AudioFormat, ChannelCount, ConnectionMode, DenoiseKind,
        NetworkAdapter, SampleRate,
    },
    fl,
    on_demand::WatcherUpdate,
    streamer::StreamerMsg,
    update::UpdateCheck,
};
use cosmic::iced::window;

/// 设置页“目标手机”下拉项。`AnyPhone` 对应清空 `preferred`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetChoice {
    AnyPhone,
    Adb { serial: String, model: String },
    Lan(IpAddr),
}

impl TargetChoice {
    pub fn spec(&self) -> Option<String> {
        match self {
            TargetChoice::AnyPhone => None,
            TargetChoice::Adb { serial, .. } => Some(format!("adb:{serial}")),
            TargetChoice::Lan(ip) => Some(format!("lan:{ip}")),
        }
    }

    /// 从配置字符串还原下拉项；`id:` 目标不在 UI 中编辑，返回 None。
    pub fn from_spec(raw: &str) -> Option<Self> {
        let (kind, value) = raw.trim().split_once(':')?;
        match kind.trim().to_ascii_lowercase().as_str() {
            "adb" if !value.trim().is_empty() => Some(TargetChoice::Adb {
                serial: value.trim().to_string(),
                model: String::new(),
            }),
            "lan" => value.trim().parse().ok().map(TargetChoice::Lan),
            _ => None,
        }
    }
}

impl Display for TargetChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TargetChoice::AnyPhone => write!(f, "{}", fl!("target_any_phone")),
            TargetChoice::Adb { serial, model } if model.trim().is_empty() => {
                write!(f, "{serial}")
            }
            TargetChoice::Adb { serial, model } => write!(f, "{model} ({serial})"),
            TargetChoice::Lan(ip) => write!(f, "LAN {ip}"),
        }
    }
}

#[derive(Debug, Clone)]
pub enum AppMsg {
    ChangeConnectionMode(ConnectionMode),
    Streamer(StreamerMsg),
    Device(AudioDevice),
    #[cfg(target_os = "linux")]
    SelectedHost(HostId),
    Adapter(NetworkAdapter),
    Connect,
    Stop,
    ToggleSettingsWindow,
    Config(ConfigMsg),
    RefreshAudioDevices,
    RefreshNetworkAdapters,
    HideWindow,
    ShowWindow,
    WindowClosed(window::Id),
    Menu(MenuMsg),
    LinkClicked(String),
    SystemTray(SystemTrayMsg),
    OnDemand(WatcherUpdate),
    /// 启动延迟 / 每 24 小时的静默更新检查。
    ScheduledUpdateCheck,
    Exit,
}

#[derive(Debug, Clone)]
pub enum ConfigMsg {
    SampleRate(SampleRate),
    ChannelCount(ChannelCount),
    AudioFormat(AudioFormat),
    UseRecommendedFormat,
    ResetDenoiseSettings,
    StartAtLogin(bool),
    StartMinimized(bool),
    AutoConnect(bool),
    DeNoise(bool),
    DeNoiseKind(DenoiseKind),
    SpeexNoiseSuppress(i32),
    SpeexVADEnabled(bool),
    SpeexVADThreshold(i32),
    SpeexAGCEnabled(bool),
    SpeexAGCTarget(i32),
    SpeexDereverbEnabled(bool),
    SpeexDereverbLevel(f32),
    Theme(AppTheme),
    Amplify(bool),
    AmplifyValue(f32),
    ToggleAboutWindow,
    PortTextInput(String),
    PortSave,
    PostAudioEffect(AudioEffect),
    TargetLatency(u32),
    TargetLatencyApply,
    OnDemandEnabled(bool),
    OnDemandEndpointInput(String),
    OnDemandEndpointSave,
    MixMode(bool),
    /// 勾选/取消一台手机参与混音（`client_id`）。
    MixClientToggle {
        client_id: String,
        selected: bool,
    },
    /// 调整一路混音增益（拖动中，只更新内存不落盘）。
    MixGain {
        client_id: String,
        gain: f32,
    },
    /// 松手后把最终增益写入配置。
    MixGainCommit {
        client_id: String,
        gain: f32,
    },
    /// 静音/取消静音一路混音。
    MixMuteToggle {
        client_id: String,
        muted: bool,
    },
    TargetSelected(TargetChoice),
    TargetFallbackAny(bool),
    TargetLanInput(String),
    TargetLanApply,
    RefreshTargetDevices,
    TargetDevices(Vec<TargetChoice>),
    CheckUpdate,
    DownloadUpdate,
    InstallUpdate,
    UpdateCheckDone(Result<Option<UpdateCheck>, String>),
    UpdateDownloadDone(Result<PathBuf, String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub enum MenuMsg {
    ClearLogs,
}

use cosmic::widget::menu::action::MenuAction;
#[cfg(target_os = "linux")]
use cpal::HostId;

impl MenuAction for MenuMsg {
    type Message = AppMsg;

    fn message(&self) -> Self::Message {
        AppMsg::Menu(*self)
    }
}
