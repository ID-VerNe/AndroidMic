//! 连续异步采样率转换（ASRC）与手机采集时钟跟踪。
//!
//! 多路混音里每台手机与 PC 声卡各跑各的晶振，名义采样率相同，实际速率却有几
//! 十到几百 ppm 的偏差。整包重采样只能把包内数据映射到目标采样率，包与包之间
//! 的累计偏差仍要靠"丢一帧/补一帧"消化，会周期性产生咔哒声。
//!
//! 这里给每条 lane 一个连续 ASRC：按小数步进读取交错 PCM，用 Catmull-Rom 三次
//! 插值生成输出。步进由两部分控制：
//! 1. 缓冲水位（低通后）的比例控制，把所有 lane 收敛到统一的目标延迟；
//! 2. `capture_ts_ns` 长基线估计出的手机/PC 时钟速率差，作为前馈。
//!
//! 能力边界：各手机的 `capture_ts_ns` 是各自单调时钟的 epoch，跨设备绝对值不
//! 可比，因此这里不做绝对相位对齐；目标是各 lane 延迟一致、相对漂移不随时间
//! 累积。`seq` 与时间戳用于检测丢包/断流并维护每路自己的连续时间线。

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// 目标缓冲水位（毫秒）：所有 lane 收敛到同一深度，播放延迟才一致。
pub const TARGET_MS: usize = 60;
/// 安全上限（毫秒）：网络突发/重连造成的大段积压直接丢回目标水位。
pub const MAX_MS: usize = 150;
/// 允许的最大比率修正（±0.5%），对应 ±5000 ppm。
pub const MAX_CORRECTION: f64 = 0.005;

/// 水位误差到步进修正的增益（1/s），闭环时间常数约 2 秒。
const LEVEL_GAIN: f64 = 0.5;
/// 水位低通平滑系数；每个混音 tick（约 10 ms）更新一次。
const LEVEL_SMOOTHING: f64 = 0.02;
/// 单个 tick 允许的步进变化，限制音高突变。
const SLEW_PER_TICK: f64 = 100e-6;
/// PC 侧到达间隔或手机时间戳间隔超过它，视为断流/换台，不参与漂移估计。
const MAX_CONTINUOUS_GAP: Duration = Duration::from_millis(500);
/// 丢包补静音的上限；更大的缺口交给重锚而不是灌静音。
const MAX_GAP_FILL_MS: usize = 100;
/// 漂移前馈的最短基线；太短会被网络抖动淹没。
const MIN_DRIFT_BASELINE: Duration = Duration::from_secs(5);
/// 漂移前馈的平滑系数（每个包一次）。
const DRIFT_SMOOTHING: f64 = 0.02;
/// 漂移估计的合理范围；超出视为测量异常（消费级晶振远小于此）。
const MAX_DRIFT: f64 = 0.002;

/// 一帧音频的到达元数据，来自 `AudioPacketMessage`。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PacketTiming {
    /// 同一连接内单调递增的包序号。
    pub seq: u64,
    /// 手机采集侧单调时钟时间戳（纳秒）；旧手机为 0。
    pub capture_ts_ns: u64,
}

/// 一路输入的连续 ASRC 缓冲：小数读指针 + 水位闭环 + 安全阀。
pub struct AsrcBuffer {
    channels: usize,
    sample_rate: usize,
    /// 交错输入样本。
    buffer: VecDeque<f32>,
    /// 下一输出帧在输入中的位置（单位：帧，含小数）。
    pos: f64,
    /// 每个输出帧消耗的输入帧数；1.0 为名义速率。
    step: f64,
    /// 手机/PC 时钟速率差前馈（dimensionless）。
    drift: f64,
    /// 低通后的水位估计（毫秒）。
    level_ms: f64,
    /// 是否已攒够目标水位、开始真正出声。
    primed: bool,
    /// 欠载补零的帧数。
    pub underrun_frames: u64,
    /// 安全阀丢弃的帧数。
    pub discarded_frames: u64,
}

impl AsrcBuffer {
    pub fn new(channels: usize, sample_rate: usize) -> Self {
        let channels = channels.max(1);
        let sample_rate = sample_rate.max(1);
        Self {
            channels,
            sample_rate,
            buffer: VecDeque::new(),
            // 插值需要 pos-1 起始的历史帧，所以从小数位置 1.0 开始。
            pos: 1.0,
            step: 1.0,
            drift: 0.0,
            level_ms: TARGET_MS as f64,
            primed: false,
            underrun_frames: 0,
            discarded_frames: 0,
        }
    }

    pub fn buffered_frames(&self) -> usize {
        self.buffer.len() / self.channels
    }

    pub fn buffered_ms(&self) -> f64 {
        self.buffered_frames() as f64 * 1000.0 / self.sample_rate as f64
    }

    /// 当前比率修正，单位 ppm（正数表示消费输入更快）。
    pub fn step_ppm(&self) -> f64 {
        (self.step - 1.0) * 1e6
    }

    /// 设置手机/PC 时钟速率差前馈；由 [`crate::audio::mixer::SessionLane`] 每个
    /// tick 从时间戳估计器同步过来。
    pub fn set_drift(&mut self, drift: f64) {
        self.drift = drift.clamp(-MAX_DRIFT, MAX_DRIFT);
    }

    /// 写入一包已转换到输出格式的交错样本。
    pub fn push(&mut self, interleaved: &[f32]) {
        self.buffer.extend(interleaved.iter().copied());
        self.trim();
    }

    /// 追加指定帧数的静音（丢包补齐）。
    pub fn push_silence(&mut self, frames: usize) {
        self.buffer
            .extend(std::iter::repeat_n(0.0, frames * self.channels));
    }

    /// 积压过多时丢弃最旧的音频，回到目标水位。只用于网络突发/重连等异常，
    /// 日常漂移由小数步进连续吸收。
    fn trim(&mut self) {
        let max = self.frames_for_ms(MAX_MS);
        let target = self.frames_for_ms(TARGET_MS);
        let buffered = self.buffered_frames();
        if buffered > max {
            let drop = buffered - target;
            self.buffer.drain(..drop * self.channels);
            self.discarded_frames += drop as u64;
            // 读位置相对队首，随丢弃同步回退；至少保留一帧历史。
            self.pos = (self.pos - drop as f64).max(1.0);
        }
    }

    /// 取 `frames` 帧交到 `out`（长度必须是 `frames * channels`）。
    /// 返回是否拿满了数据；不足部分补零并计入欠载。
    pub fn take(&mut self, frames: usize, out: &mut [f32]) -> bool {
        debug_assert_eq!(out.len(), frames * self.channels);

        // 启动预填充：先攒够目标水位再开始出声，保证多路初始延迟一致。
        if !self.primed {
            if self.buffered_frames() < self.frames_for_ms(TARGET_MS) {
                out.fill(0.0);
                self.update_level();
                return false;
            }
            self.primed = true;
        }

        self.control_step();

        let channels = self.channels;
        let buffered = self.buffered_frames();
        let mut produced = 0usize;
        while produced < frames {
            let index = self.pos.floor() as usize;
            // 三次插值需要 index-1 ..= index+2 四个点。
            if index + 2 >= buffered {
                break;
            }
            let t = self.pos - index as f64;
            for channel in 0..channels {
                let p0 = self.sample(index - 1, channel);
                let p1 = self.sample(index, channel);
                let p2 = self.sample(index + 1, channel);
                let p3 = self.sample(index + 2, channel);
                out[produced * channels + channel] = cubic(p0, p1, p2, p3, t);
            }
            produced += 1;
            self.pos += self.step;
        }

        if produced < frames {
            out[produced * channels..].fill(0.0);
            self.underrun_frames += (frames - produced) as u64;
        }

        // 丢弃已消费的整帧，保留一帧历史供下一次插值。
        let consumed = self.pos.floor() as usize;
        if consumed > 1 {
            let drop = (consumed - 1).min(self.buffered_frames());
            self.buffer.drain(..drop * channels);
            self.pos -= drop as f64;
        }

        // 明显欠载（缓冲被抽干）后重新预填充：短暂停顿后按目标延迟重新对齐，
        // 而不是让水位在 0 附近徘徊、持续欠载。
        if produced < frames && self.buffered_frames() < self.frames_for_ms(10) {
            self.primed = false;
        }

        self.update_level();
        produced == frames
    }

    /// 采样一个通道的输入帧；索引由调用方保证在范围内。
    fn sample(&self, index: usize, channel: usize) -> f32 {
        self.buffer[index * self.channels + channel]
    }

    /// 水位闭环：用低通后的水位误差生成步进，并限制单 tick 变化量。
    fn control_step(&mut self) {
        let error_s = (self.level_ms - TARGET_MS as f64) / 1000.0;
        let desired = (1.0 + self.drift + LEVEL_GAIN * error_s)
            .clamp(1.0 - MAX_CORRECTION, 1.0 + MAX_CORRECTION);
        let delta = (desired - self.step).clamp(-SLEW_PER_TICK, SLEW_PER_TICK);
        self.step = (self.step + delta).clamp(1.0 - MAX_CORRECTION, 1.0 + MAX_CORRECTION);
    }

    fn update_level(&mut self) {
        let current = self.buffered_ms();
        self.level_ms += LEVEL_SMOOTHING * (current - self.level_ms);
    }

    fn frames_for_ms(&self, ms: usize) -> usize {
        (self.sample_rate * ms / 1000).max(1)
    }
}

/// Catmull-Rom 三次插值：`t` 是 `p1` 到 `p2` 之间的小数位置。
#[inline]
fn cubic(p0: f32, p1: f32, p2: f32, p3: f32, t: f64) -> f32 {
    let t = t as f32;
    let a = -0.5 * p0 + 1.5 * p1 - 1.5 * p2 + 0.5 * p3;
    let b = p0 - 2.5 * p1 + 2.0 * p2 - 0.5 * p3;
    let c = -0.5 * p0 + 0.5 * p2;
    ((a * t + b) * t + c) * t + p1
}

/// 一路手机的采集时钟跟踪：`seq` 连续性、丢包补静音与 ppm 漂移估计。
pub struct ClockTracker {
    sample_rate: usize,
    /// 连续时间线的锚点（第一条有效时间戳及其到达时刻）。
    anchor_at: Option<Instant>,
    anchor_ts_ns: Option<u64>,
    last_at: Option<Instant>,
    last_ts_ns: Option<u64>,
    last_seq: Option<u64>,
    /// 手机时钟相对 PC 单调时钟的速率差（dimensionless）。
    drift: f64,
    /// 时间线被重置的次数（换台/静音恢复/大跳变）。
    pub resets: u64,
    /// 因丢包补齐的静音帧数。
    pub filled_frames: u64,
}

impl ClockTracker {
    pub fn new(sample_rate: usize) -> Self {
        Self {
            sample_rate: sample_rate.max(1),
            anchor_at: None,
            anchor_ts_ns: None,
            last_at: None,
            last_ts_ns: None,
            last_seq: None,
            drift: 0.0,
            resets: 0,
            filled_frames: 0,
        }
    }

    pub fn drift(&self) -> f64 {
        self.drift
    }

    /// 记录一个音频包的到达。返回需要在该包之前插入的静音帧数。
    ///
    /// - 旧手机（`capture_ts_ns == 0`）不参与，返回 0；
    /// - `seq` 跳号说明丢了整包，按当前包长补齐，避免该路整体前移；
    /// - 时间戳倒退/间隔过大（静音恢复、换台、系统休眠）视为断流，重锚时间线。
    pub fn observe(&mut self, timing: PacketTiming, now: Instant, frames: usize) -> usize {
        if timing.capture_ts_ns == 0 {
            self.reset();
            return 0;
        }

        let Some(last_ts) = self.last_ts_ns else {
            self.anchor(now, timing);
            return 0;
        };
        let Some(last_seq) = self.last_seq else {
            self.anchor(now, timing);
            return 0;
        };
        let Some(last_at) = self.last_at else {
            self.anchor(now, timing);
            return 0;
        };

        let arrival_gap = now.saturating_duration_since(last_at);
        let ts_gap_ns = timing.capture_ts_ns.saturating_sub(last_ts);
        let continuous = timing.capture_ts_ns > last_ts
            && timing.seq > last_seq
            && arrival_gap <= MAX_CONTINUOUS_GAP
            && ts_gap_ns <= MAX_CONTINUOUS_GAP.as_nanos() as u64;

        if !continuous {
            self.reset();
            self.anchor(now, timing);
            self.resets += 1;
            return 0;
        }

        let lost = (timing.seq - last_seq - 1) as usize;
        let lost_frames = lost.saturating_mul(frames);
        // 缺口太大时不灌静音（会引入不可接受的延迟），直接重锚并接受一次
        // 时间线跳变；只有普通丢包才补等长静音。
        if lost_frames > self.frames_for_ms(MAX_GAP_FILL_MS) {
            self.reset();
            self.anchor(now, timing);
            self.resets += 1;
            return 0;
        }
        let fill = lost_frames;
        self.filled_frames += fill as u64;

        self.update_drift(now, timing.capture_ts_ns);
        self.last_at = Some(now);
        self.last_ts_ns = Some(timing.capture_ts_ns);
        self.last_seq = Some(timing.seq);
        fill
    }

    /// 以当前包为起点重锚时间线；漂移重新学习。
    fn anchor(&mut self, now: Instant, timing: PacketTiming) {
        self.anchor_at = Some(now);
        self.anchor_ts_ns = Some(timing.capture_ts_ns);
        self.last_at = Some(now);
        self.last_ts_ns = Some(timing.capture_ts_ns);
        self.last_seq = Some(timing.seq);
        self.drift = 0.0;
    }

    fn reset(&mut self) {
        self.anchor_at = None;
        self.anchor_ts_ns = None;
        self.last_at = None;
        self.last_ts_ns = None;
        self.last_seq = None;
        self.drift = 0.0;
    }

    /// 长基线速率差：`Δ手机时间戳 / ΔPC 时间 - 1`。基线越长，网络抖动占比越小。
    fn update_drift(&mut self, now: Instant, ts_ns: u64) {
        let (Some(anchor_at), Some(anchor_ts)) = (self.anchor_at, self.anchor_ts_ns) else {
            return;
        };
        let span = now.saturating_duration_since(anchor_at);
        if span < MIN_DRIFT_BASELINE || ts_ns <= anchor_ts {
            return;
        }
        let estimate = (ts_ns - anchor_ts) as f64 / span.as_nanos() as f64 - 1.0;
        if estimate.abs() <= MAX_DRIFT {
            self.drift += DRIFT_SMOOTHING * (estimate - self.drift);
        }
    }

    fn frames_for_ms(&self, ms: usize) -> usize {
        (self.sample_rate * ms / 1000).max(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: usize = 48_000;
    const PRE: usize = RATE * TARGET_MS / 1000;

    #[test]
    fn cubic_hits_the_endpoints_and_midpoint() {
        assert_eq!(cubic(0.0, 1.0, 2.0, 3.0, 0.0), 1.0);
        assert!((cubic(0.0, 1.0, 2.0, 3.0, 1.0) - 2.0).abs() < 1e-6);
        // 线性斜坡的中点应落在两帧之间。
        assert!((cubic(0.0, 1.0, 2.0, 3.0, 0.5) - 1.5).abs() < 1e-6);
    }

    #[test]
    fn step_one_reproduces_the_input() {
        let mut asrc = AsrcBuffer::new(1, RATE);
        let input: Vec<f32> = (0..PRE + 480).map(|i| i as f32 / 1000.0).collect();
        asrc.push(&input);

        let mut out = vec![0.0; 480];
        assert!(asrc.take(480, &mut out));

        // 小数指针从 1.0 开始、步进 1.0：输出与输入逐样本相同（整体后移一帧）。
        for (i, sample) in out.iter().enumerate() {
            assert!((sample - input[i + 1]).abs() < 1e-6, "frame {i}");
        }
    }

    #[test]
    fn fractional_step_consumes_more_or_less_input() {
        let input: Vec<f32> = (0..PRE + 960).map(|i| i as f32).collect();

        let mut fast = AsrcBuffer::new(1, RATE);
        fast.push(&input);
        fast.primed = true;
        fast.step = 1.002;
        fast.drift = 0.002;
        fast.level_ms = TARGET_MS as f64;
        let mut out = vec![0.0; 480];
        fast.take(480, &mut out);
        // 第 480 个输出对应输入位置 1 + 479*1.002 ≈ 480.96。
        assert!(
            (out[479] - 480.958).abs() < 0.01,
            "fast last sample {}",
            out[479]
        );

        let mut slow = AsrcBuffer::new(1, RATE);
        slow.push(&input);
        slow.primed = true;
        slow.step = 0.998;
        slow.drift = -0.002;
        slow.level_ms = TARGET_MS as f64;
        slow.take(480, &mut out);
        // 慢速步进读到更早的输入位置：1 + 479*0.998 ≈ 479.04。
        assert!(
            (out[479] - 479.042).abs() < 0.01,
            "slow last sample {}",
            out[479]
        );
    }

    #[test]
    fn priming_waits_for_the_target_level() {
        let mut asrc = AsrcBuffer::new(1, RATE);
        asrc.push(&vec![0.5; 480]);

        let mut out = vec![1.0; 480];
        assert!(!asrc.take(480, &mut out));
        assert!(out.iter().all(|sample| *sample == 0.0));

        asrc.push(&vec![0.5; PRE - 480]);
        assert!(asrc.take(480, &mut out));
        assert!(out.iter().all(|sample| (*sample - 0.5).abs() < 1e-6));
    }

    #[test]
    fn backlog_is_trimmed_to_target() {
        let mut asrc = AsrcBuffer::new(1, RATE);
        asrc.push(&vec![0.1; RATE * 200 / 1000]);

        assert_eq!(asrc.buffered_frames(), PRE);
        assert_eq!(
            asrc.discarded_frames,
            (RATE * (200 - TARGET_MS) / 1000) as u64
        );
    }

    #[test]
    fn underrun_outputs_silence_and_resumes() {
        let mut asrc = AsrcBuffer::new(1, RATE);
        asrc.push(&vec![0.25; PRE]);

        let mut out = vec![0.0; 480];
        assert!(asrc.take(480, &mut out));

        // 抽干缓冲后持续补零。
        let mut drained = false;
        for _ in 0..40 {
            if !asrc.take(480, &mut out) {
                drained = true;
                break;
            }
        }
        assert!(drained);
        assert_eq!(*out.last().unwrap_or(&1.0), 0.0);
        assert!(asrc.underrun_frames > 0);

        asrc.push(&vec![0.25; PRE]);
        assert!(asrc.take(480, &mut out));
        assert!(out.iter().all(|sample| (*sample - 0.25).abs() < 1e-6));
    }

    #[test]
    fn drift_estimate_tracks_timestamp_progress() {
        let start = Instant::now();
        let mut clock = ClockTracker::new(RATE);
        let drift = 100e-6;

        // 12 秒、每 20 ms 一个包，手机时间戳比 PC 快 100 ppm。
        for step in 0..=600u64 {
            let elapsed = Duration::from_millis(step * 20);
            let ts = 1_000_000_000 + (step as f64 * 20_000_000.0 * (1.0 + drift)) as u64;
            clock.observe(
                PacketTiming {
                    seq: step,
                    capture_ts_ns: ts,
                },
                start + elapsed,
                960,
            );
        }

        let ppm = clock.drift() * 1e6;
        assert!((ppm - 100.0).abs() < 10.0, "estimated {ppm} ppm");
    }

    #[test]
    fn seq_gap_fills_silence() {
        let start = Instant::now();
        let mut clock = ClockTracker::new(RATE);
        let ts = |ms: u64| 1_000_000_000 + ms * 1_000_000;

        assert_eq!(
            clock.observe(
                PacketTiming {
                    seq: 1,
                    capture_ts_ns: ts(0)
                },
                start,
                960
            ),
            0
        );
        // 丢了一个包（seq 1 -> 3）。
        assert_eq!(
            clock.observe(
                PacketTiming {
                    seq: 3,
                    capture_ts_ns: ts(40)
                },
                start + Duration::from_millis(40),
                960
            ),
            960
        );
        assert_eq!(clock.filled_frames, 960);
        // 连续的包不再补。
        assert_eq!(
            clock.observe(
                PacketTiming {
                    seq: 4,
                    capture_ts_ns: ts(60)
                },
                start + Duration::from_millis(60),
                960
            ),
            0
        );
    }

    #[test]
    fn big_timestamp_jump_reanchors_instead_of_filling() {
        let start = Instant::now();
        let mut clock = ClockTracker::new(RATE);

        clock.observe(
            PacketTiming {
                seq: 1,
                capture_ts_ns: 1_000_000_000,
            },
            start,
            960,
        );
        // 静音恢复/换台：时间戳跳了 2 秒。
        let fill = clock.observe(
            PacketTiming {
                seq: 2,
                capture_ts_ns: 3_000_000_000,
            },
            start + Duration::from_secs(2),
            960,
        );

        assert_eq!(fill, 0);
        assert_eq!(clock.resets, 1);
        assert_eq!(clock.filled_frames, 0);
    }

    #[test]
    fn oversized_seq_gap_reanchors_instead_of_filling() {
        let start = Instant::now();
        let mut clock = ClockTracker::new(RATE);

        clock.observe(
            PacketTiming {
                seq: 1,
                capture_ts_ns: 1_000_000_000,
            },
            start,
            960,
        );
        // 丢了约 198 个包，远超补静音上限：重锚而不是灌静音。
        let fill = clock.observe(
            PacketTiming {
                seq: 200,
                capture_ts_ns: 1_500_000_000,
            },
            start + Duration::from_millis(500),
            960,
        );

        assert_eq!(fill, 0);
        assert_eq!(clock.resets, 1);
        assert_eq!(clock.filled_frames, 0);
    }

    #[test]
    fn arrival_gap_reanchors_even_with_continuous_timestamps() {
        let start = Instant::now();
        let mut clock = ClockTracker::new(RATE);

        clock.observe(
            PacketTiming {
                seq: 1,
                capture_ts_ns: 1_000_000_000,
            },
            start,
            960,
        );
        // 手机时间戳连续，但 PC 侧 2 秒没收到任何包（系统休眠/网络中断）。
        let fill = clock.observe(
            PacketTiming {
                seq: 2,
                capture_ts_ns: 1_040_000_000,
            },
            start + Duration::from_secs(2),
            960,
        );

        assert_eq!(fill, 0);
        assert_eq!(clock.resets, 1);
    }

    #[test]
    fn legacy_packets_without_timestamp_are_ignored() {
        let mut clock = ClockTracker::new(RATE);
        let fill = clock.observe(PacketTiming::default(), Instant::now(), 960);

        assert_eq!(fill, 0);
        assert_eq!(clock.drift(), 0.0);
        assert_eq!(clock.filled_frames, 0);
    }
}
