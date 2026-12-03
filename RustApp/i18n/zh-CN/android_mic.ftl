audio_device = 音频设备
settings = 设置
network_adapter = 网络适配器
port = 端口
save = 保存
connection = 建立连接
connection_tcp = WIFI / 局域网 (TCP)
connection_udp = WIFI / 局域网 (UDP)
connection_usb = USB 串口
connection_adb = USB Adb
none = 无

tray_show_window = 显示窗口
tray_connect = 连接
tray_disconnect = 断开连接
tray_stop_listening = 停止监听
tray_exit = 退出
minimized_to_tray = 应用程序已最小化到系统托盘

state_disconnected = 已断开连接
state_listening = 正在监听
state_connected = 已连接

connect = 连接
listening = 正在监听...
disconnect = 断开连接
waiting = 正在等待...

title_audio_format = 音频格式
sample_rate = 采样率
channel_count = 通道数量
audio_format = 音频格式
use_recommended_audio_format = 使用推荐的音频格式

title_connection = 建立连接

denoise = 降噪
denoise_enabled = 启用
denoise_type = 类型

voice_activity_detection = 语音活动检测 (VAD)
voice_activity_detection_enabled = 启用

gain_control = 增益控制
auto_gain_control = 自动增益控制 (AGC)

dereverberation = 去混响
dereverberation_enabled = 启用

reset_denoise_settings = 重置降噪设置

title_app = 应用程序

start_at_login = 开机启动
start_minimized = 最小化启动
auto_connect = 启动时连接
theme = 主题
amplify = 放大

about = 关于
about_open = 打开
repository = 开源仓库
issues_tracker = 报告问题

main_window_title = AndroidMic
settings_window_title = 设置

system_theme = 跟随系统
dark_theme = 暗色
light_theme = 亮色
hight_contrast_dark_theme = 高对比度暗色
hight_contrast_light_theme = 高对比度亮色

mono = 单声道
stereo = 立体声

clear_logs = 清空日志
target_latency = 抖动缓冲

on_demand = 按需采集
on_demand_enabled = 启用
on_demand_endpoint = 采集端点
on_demand_state_standby = 按需待命
on_demand_state_capturing = 采集中
on_demand_state_degraded = 降级常开
on_demand_state_legacy = 旧版不支持：常开

connection_auto = 自动
connection_auto_hint = 插线走 USB，拔线走 Wi-Fi。监听所有网络接口。
connection_manual = 手动指定
fallback_address = 备用地址
fallback_address_hint = 拔线后使用
path_usb = USB
path_wifi = Wi-Fi { $ip }
state_connected_path = 已连接 · { $path }
state_connected_client = 已连接 · { $name } · { $path }
state_connected_fallback = 已连接 · { $name }（回退） · { $path }
target_any_phone = 任意手机
settings_target_phone = 目标手机
settings_target_fallback = 目标不在线时允许其他手机接入
settings_target_lan = 目标 LAN 地址
settings_target_hint = 只有选中的手机可以推流；留空表示任意手机。
target_lan_invalid = LAN 地址无效
listening_auto_hint = 正在监听 — 等待手机通过 USB 或 Wi-Fi 连接。手机端也需要选择「自动」。
usb_link_lost = USB 链路断开，正在通过 Wi-Fi 重连…

title_updates = 软件更新
update_current_version = 当前版本：{ $version }
update_last_checked = 上次检查：{ $time }
update_never_checked = 上次检查：从未
update_idle = 尚未检查
update_checking = 正在检查更新…
update_up_to_date = 已是最新版本
update_available = 发现新版本 { $version }
update_downloading = 正在下载 { $version }…
update_ready = 已下载版本 { $version }
update_check = 检查更新
update_download = 下载更新
update_install = 立即安装并重启
update_failed = 更新失败
update_restart_note = 安装会退出应用，完成后自动重启。
mix_mode = 多麦克风混音
mix_mode_enabled = 启用多麦克风混音（实验）
mix_mode_hint = 最多混合两路带采集时间戳的手机；关闭时只有一台手机出声，其余保持热备。
mix_devices = 参与混音的设备
mix_devices_hint = 最多勾选 2 台；未勾选时按目标优先级自动选择（先到先得）。
mix_devices_empty = 暂无可混音设备（手机端需为新版并已完成连接）。
mix_device_offline = 未连接
mix_mute = 静音
