//! 混音诊断落盘：把每个 tick 的每路贡献与最终输出写成原始 f32，供离线测量。
//!
//! 只在设置了 `ANDROIDMIC_MIX_DUMP=<目录>` 时启用，默认完全不产生 IO。落盘
//! 发生在混音 tick（10 ms）里，每次只追加本 tick 的样本，所以：
//! - 同一 tick 内各路帧数相同，文件里的样本索引天然对齐，互相关不需要时间戳；
//! - 进程异常退出最多丢最后一个未 flush 的缓冲，已写部分仍然可读。
//!
//! 文件布局（`<root>/mix-<yyyyMMdd-HHmmss>/`）：
//! - `lane-<id>.f32`：该路 post-ASRC、post-gain 的交错 f32 样本
//! - `mixed.f32`：软限幅之后的最终输出（与写进播放缓冲的数据一致）
//! - `meta.json`：采样率、声道、tick 帧数、lane 与手机的对应关系

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use log::{debug, warn};

/// 打开混音落盘的环境变量；未设置或为空表示关闭。
pub const ENV_MIX_DUMP: &str = "ANDROIDMIC_MIX_DUMP";

/// 落盘缓冲的 flush 间隔：30 分钟的长跑也要能中断后读到最后 1 秒。
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);

/// 一路 lane 的身份信息，只有 PC 侧知道，落进 meta 方便对照设备。
#[derive(Debug, Clone, PartialEq, Eq)]
struct LaneInfo {
    client_id: String,
    name: String,
}

/// 一次混音运行的诊断导出。
pub struct MixDump {
    dir: PathBuf,
    sample_rate: usize,
    channels: usize,
    tick_frames: usize,
    lanes: BTreeMap<u64, BufWriter<File>>,
    mixed: BufWriter<File>,
    info: BTreeMap<u64, LaneInfo>,
    /// 已落盘的帧数（每个 tick 加本 tick 实际写入的帧数）。
    frames: u64,
    /// 本次运行的起始时间，写进 meta 便于和日志对齐。
    started: String,
    last_flush: Instant,
    meta_dirty: bool,
    /// 写失败后停用，避免音频线程里反复报错。
    failed: bool,
    /// 复用缓冲，避免每个 tick 分配。
    scratch: Vec<u8>,
}

impl MixDump {
    /// 从环境变量创建；未设置或创建失败都返回 `None`（诊断功能不能影响音频）。
    pub fn from_env(sample_rate: usize, channels: usize, tick_frames: usize) -> Option<Self> {
        let root = std::env::var_os(ENV_MIX_DUMP)?;
        if root.is_empty() {
            return None;
        }
        let root = PathBuf::from(root);
        match Self::create(&root, sample_rate, channels, tick_frames) {
            Ok(dump) => Some(dump),
            Err(e) => {
                warn!(
                    "mix dump disabled: cannot create directory under {}: {e}",
                    root.display()
                );
                None
            }
        }
    }

    /// 在 `root` 下新建本次运行的目录并写初始 meta。
    pub fn create(
        root: &Path,
        sample_rate: usize,
        channels: usize,
        tick_frames: usize,
    ) -> io::Result<Self> {
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        // 同一秒里重建混音（改设置、重连）会撞上同一个目录名；直接复用会
        // `File::create` 截断上一份数据，所以撞名时加序号另开一份。
        let mut dir = root.join(format!("mix-{stamp}"));
        let mut suffix = 1;
        while dir.exists() {
            dir = root.join(format!("mix-{stamp}-{suffix}"));
            suffix += 1;
        }
        fs::create_dir_all(&dir)?;
        let mixed = BufWriter::with_capacity(64 * 1024, File::create(dir.join("mixed.f32"))?);
        let mut dump = Self {
            dir,
            sample_rate: sample_rate.max(1),
            channels: channels.max(1),
            tick_frames: tick_frames.max(1),
            lanes: BTreeMap::new(),
            mixed,
            info: BTreeMap::new(),
            frames: 0,
            started: chrono::Local::now().to_rfc3339(),
            last_flush: Instant::now(),
            meta_dirty: true,
            failed: false,
            scratch: Vec::with_capacity(tick_frames.max(1) * channels.max(1) * 4),
        };
        dump.write_meta()?;
        Ok(dump)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 记录 lane 与手机身份的对应关系；身份变化时重写 meta。
    pub fn set_lane_info(&mut self, id: u64, client_id: &str, name: &str) {
        let info = LaneInfo {
            client_id: client_id.to_string(),
            name: name.to_string(),
        };
        if self.info.get(&id) != Some(&info) {
            self.info.insert(id, info);
            self.meta_dirty = true;
        }
    }

    /// 追加一路本 tick 的输出（post-ASRC、post-gain）。
    pub fn write_lane(&mut self, id: u64, samples: &[f32]) {
        if self.failed {
            return;
        }
        if !self.lanes.contains_key(&id) {
            match File::create(self.dir.join(format!("lane-{id}.f32"))) {
                Ok(file) => {
                    let mut writer = BufWriter::with_capacity(16 * 1024, file);
                    // 后加入的 lane 要把之前的时间线补成静音，否则各文件的样本
                    // 索引对不上同一个 tick。
                    if let Err(e) = pad_silence(&mut writer, self.frames, self.channels) {
                        warn!("mix dump: cannot pad lane {id}: {e}");
                        self.failed = true;
                        return;
                    }
                    self.lanes.insert(id, writer);
                    self.meta_dirty = true;
                    debug!("mix dump: lane {id} opened at frame {}", self.frames);
                }
                Err(e) => {
                    warn!("mix dump: cannot create lane {id} file: {e}");
                    self.failed = true;
                    return;
                }
            }
        }
        if let Some(writer) = self.lanes.get_mut(&id) {
            if let Err(e) = write_samples(&mut self.scratch, writer, samples) {
                warn!("mix dump: write failed: {e}");
                self.failed = true;
            }
        }
    }

    /// 追加本 tick 的最终混合输出。
    pub fn write_mixed(&mut self, samples: &[f32]) {
        if self.failed {
            return;
        }
        if let Err(e) = write_samples(&mut self.scratch, &mut self.mixed, samples) {
            warn!("mix dump: write failed: {e}");
            self.failed = true;
        }
    }

    /// 一个 tick 收尾：累计本 tick 实际写入的帧数，按固定节奏 flush 并刷新 meta。
    ///
    /// 必须按真实帧数累计：调用方一次可能混 10 ms，也可能因事件循环卡顿混 50 ms，
    /// 用固定的 `tick_frames` 会让后加入 lane 的补零位置和 `frames` 元信息都失真。
    pub fn tick(&mut self, frames: usize) {
        if self.failed {
            return;
        }
        self.frames += frames as u64;
        if self.last_flush.elapsed() >= FLUSH_INTERVAL {
            if let Err(e) = self.flush() {
                warn!("mix dump: flush failed: {e}");
                self.failed = true;
            } else {
                // debug 级别：只有显式打开 `android_mic::audio::dump=debug` 才输出。
                debug!(
                    "mix dump: {} frame(s), {} lane file(s)",
                    self.frames,
                    self.lanes.len()
                );
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        for writer in self.lanes.values_mut() {
            writer.flush()?;
        }
        self.mixed.flush()?;
        if self.meta_dirty {
            self.write_meta()?;
            self.meta_dirty = false;
        }
        self.last_flush = Instant::now();
        Ok(())
    }

    fn write_meta(&mut self) -> io::Result<()> {
        let mut json = String::new();
        json.push_str("{\n");
        json.push_str(&format!("  \"format\": \"f32le-interleaved\",\n"));
        json.push_str(&format!("  \"sample_rate\": {},\n", self.sample_rate));
        json.push_str(&format!("  \"channels\": {},\n", self.channels));
        json.push_str(&format!("  \"tick_frames\": {},\n", self.tick_frames));
        json.push_str(&format!("  \"frames\": {},\n", self.frames));
        json.push_str(&format!("  \"started\": \"{}\",\n", self.started));
        json.push_str("  \"lanes\": [\n");
        let entries: Vec<String> = self
            .info
            .iter()
            .map(|(id, info)| {
                format!(
                    "    {{\"id\": {id}, \"file\": \"lane-{id}.f32\", \"client_id\": \"{}\", \"name\": \"{}\"}}",
                    escape(&info.client_id),
                    escape(&info.name)
                )
            })
            .collect();
        json.push_str(&entries.join(",\n"));
        json.push_str("\n  ]\n}\n");
        fs::write(self.dir.join("meta.json"), json)
    }
}

impl Drop for MixDump {
    fn drop(&mut self) {
        if self.failed {
            return;
        }
        if let Err(e) = self.flush() {
            warn!("mix dump: final flush failed: {e}");
        }
    }
}

/// 最小 JSON 字符串转义：这些字段来自手机上报的名称，可能带引号或反斜杠。
fn escape(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

/// 把 f32 交错样本转成小端字节追加到 writer；`scratch` 由调用方复用。
fn write_samples(
    scratch: &mut Vec<u8>,
    writer: &mut BufWriter<File>,
    samples: &[f32],
) -> io::Result<()> {
    scratch.clear();
    scratch.reserve(samples.len() * 4);
    for sample in samples {
        scratch.extend_from_slice(&sample.to_le_bytes());
    }
    writer.write_all(scratch)
}

/// 给后加入的 lane 补静音，让它的样本 0 对齐 dump 的时间线起点。
fn pad_silence(writer: &mut BufWriter<File>, frames: u64, channels: usize) -> io::Result<()> {
    let mut remaining = frames.saturating_mul(channels as u64).saturating_mul(4);
    // 分块写：一台手机在 30 分钟长跑末尾才加入时，补的量可能接近 1 GB。
    const CHUNK: usize = 1 << 20;
    let zeros = vec![0u8; CHUNK];
    while remaining > 0 {
        let take = remaining.min(CHUNK as u64) as usize;
        writer.write_all(&zeros[..take])?;
        remaining -= take as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_root(label: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "android_mic_mix_dump_{}_{}_{label}",
            std::process::id(),
            chrono::Local::now().format("%H%M%S%.3f")
        ));
        fs::create_dir_all(&path).expect("create temp root");
        path
    }

    fn read_f32(path: &Path) -> Vec<f32> {
        let bytes = fs::read(path).expect("read dump");
        bytes
            .chunks_exact(4)
            .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
            .collect()
    }

    #[test]
    fn dump_writes_aligned_lane_and_mixed_files() {
        let root = temp_root("aligned");
        let mut dump = MixDump::create(&root, 48_000, 2, 480).expect("create dump");
        dump.set_lane_info(1, "client-a", "MI 9");
        dump.set_lane_info(2, "client-b", "MEIZU 20");

        for i in 0..3 {
            let lane_a = vec![0.25 + i as f32; 480 * 2];
            let lane_b = vec![0.5; 480 * 2];
            dump.write_lane(1, &lane_a);
            dump.write_lane(2, &lane_b);
            dump.write_mixed(&vec![0.75; 480 * 2]);
            dump.tick(480);
        }
        drop(dump);

        let dir = fs::read_dir(&root)
            .expect("list root")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.is_dir())
            .expect("run directory");
        let lane_a = read_f32(&dir.join("lane-1.f32"));
        let lane_b = read_f32(&dir.join("lane-2.f32"));
        let mixed = read_f32(&dir.join("mixed.f32"));

        // 同一 tick 内写入，三份文件的长度必须一致，样本索引才对得上。
        assert_eq!(lane_a.len(), 3 * 480 * 2);
        assert_eq!(lane_b.len(), lane_a.len());
        assert_eq!(mixed.len(), lane_a.len());
        assert!((lane_a[0] - 0.25).abs() < 1e-6);
        assert!((lane_a[480 * 2] - 1.25).abs() < 1e-6);

        let meta = fs::read_to_string(dir.join("meta.json")).expect("read meta");
        assert!(meta.contains("\"sample_rate\": 48000"));
        assert!(meta.contains("\"channels\": 2"));
        assert!(meta.contains("\"frames\": 1440"));
        assert!(meta.contains("\"client_id\": \"client-a\""));
        assert!(meta.contains("\"name\": \"MI 9\""));
    }

    #[test]
    fn late_lane_is_padded_to_the_same_timeline() {
        let root = temp_root("late-lane");
        let mut dump = MixDump::create(&root, 48_000, 2, 480).expect("create dump");

        for _ in 0..2 {
            dump.write_lane(1, &vec![0.25; 480 * 2]);
            dump.write_mixed(&vec![0.25; 480 * 2]);
            dump.tick(480);
        }
        // 第三个 tick 才有第二路：文件开头必须补两个 tick 的静音。
        dump.write_lane(1, &vec![0.5; 480 * 2]);
        dump.write_lane(2, &vec![0.5; 480 * 2]);
        dump.write_mixed(&vec![0.5; 480 * 2]);
        dump.tick(480);
        drop(dump);

        let dir = fs::read_dir(&root)
            .expect("list root")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.is_dir())
            .expect("run directory");
        let lane_a = read_f32(&dir.join("lane-1.f32"));
        let lane_b = read_f32(&dir.join("lane-2.f32"));
        let mixed = read_f32(&dir.join("mixed.f32"));

        assert_eq!(lane_a.len(), 3 * 480 * 2);
        assert_eq!(lane_b.len(), lane_a.len());
        assert_eq!(mixed.len(), lane_a.len());
        // 第二路前 960 帧（2 tick × 480 帧 × 2 声道 = 1920 个样本）是补的静音。
        assert!(lane_b[..1920].iter().all(|sample| *sample == 0.0));
        assert!((lane_b[1920] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn meta_escapes_quotes_in_device_name() {
        let root = temp_root("escape");
        let mut dump = MixDump::create(&root, 48_000, 1, 480).expect("create dump");
        dump.set_lane_info(1, "id", "Xiaomi \"MI 9\"");
        drop(dump);

        let dir = fs::read_dir(&root)
            .expect("list root")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.is_dir())
            .expect("run directory");
        let meta = fs::read_to_string(dir.join("meta.json")).expect("read meta");
        assert!(meta.contains("Xiaomi \\\"MI 9\\\""));
    }
}
