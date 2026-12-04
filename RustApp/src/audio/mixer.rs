//! 多路实时混音。
//!
//! 每个 session 一条 [`SessionLane`]：上游已经把音频解码、降噪并重采样到输出
//! 格式，这里负责缓冲、用连续 ASRC 吸收手机与声卡的时钟差，并给混音器提供
//! 固定帧长。所有 lane 的帧在 [`Mixer::mix`] 中求和并软限幅。
//!
//! 跨设备能力边界：各手机的 `capture_ts_ns` epoch 不同，无法做样本级绝对同步；
//! 这里只保证各 lane 收敛到同一缓冲延迟，并让相对漂移不随时间累积。

use std::collections::BTreeMap;
use std::time::Instant;

use super::asrc::{AsrcBuffer, ClockTracker, PacketTiming};
use super::dump::MixDump;

/// 混音 tick 周期（毫秒）。
pub const MIX_TICK_MS: u64 = 10;

/// 软限幅的拐点：低于它的样本原样通过。
const LIMIT_KNEE: f32 = 0.7;

/// 一路输入：连续 ASRC 缓冲 + 手机时钟跟踪 + 每路 gain/mute。
pub struct SessionLane {
    channels: usize,
    asrc: AsrcBuffer,
    clock: ClockTracker,
    gain: f32,
    muted: bool,
    /// 自上次读取以来的峰值（已应用 gain/mute）。
    peak: f32,
}

impl SessionLane {
    pub fn new(channels: usize, sample_rate: usize) -> Self {
        let channels = channels.max(1);
        Self {
            channels,
            asrc: AsrcBuffer::new(channels, sample_rate),
            clock: ClockTracker::new(sample_rate),
            gain: 1.0,
            muted: false,
            peak: 0.0,
        }
    }

    /// 读取并清零区间峰值；调用方按自己的上报节奏取，避免电平闪烁。
    pub fn take_peak(&mut self) -> f32 {
        std::mem::take(&mut self.peak)
    }

    pub fn set_gain(&mut self, gain: f32) {
        self.gain = gain.max(0.0);
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    pub fn buffered_frames(&self) -> usize {
        self.asrc.buffered_frames()
    }

    pub fn buffered_ms(&self) -> f64 {
        self.asrc.buffered_ms()
    }

    /// 手机/PC 时钟速率差，单位 ppm，仅用于诊断。
    pub fn drift_ppm(&self) -> f64 {
        self.clock.drift() * 1e6
    }

    /// 当前 ASRC 比率修正，单位 ppm，仅用于诊断。
    pub fn step_ppm(&self) -> f64 {
        self.asrc.step_ppm()
    }

    /// 安全阀丢弃的帧数。
    pub fn dropped_frames(&self) -> u64 {
        self.asrc.discarded_frames
    }

    /// 欠载补零的帧数。
    pub fn underrun_frames(&self) -> u64 {
        self.asrc.underrun_frames
    }

    /// 因丢包补齐的静音帧数。
    pub fn gap_filled_frames(&self) -> u64 {
        self.clock.filled_frames
    }

    /// 写入一包已转换到输出格式的交错样本（不带时间戳，供测试/降级路径使用）。
    pub fn push(&mut self, interleaved: &[f32]) {
        self.asrc.push(interleaved);
    }

    /// 写入一包音频，并用 `seq` / `capture_ts_ns` 维护该路的连续时间线：
    /// 丢包补等长静音，断流/换台则重锚，不把缺口压缩掉。
    pub fn push_timed(&mut self, interleaved: &[f32], timing: PacketTiming, now: Instant) {
        let frames = interleaved.len() / self.channels;
        let fill = self.clock.observe(timing, now, frames);
        if fill > 0 {
            self.asrc.push_silence(fill);
        }
        self.asrc.push(interleaved);
    }

    /// 取 `frames` 帧到 `out`（长度必须是 `frames * channels`），不足补静音。
    /// 返回本 tick 是否拿满了数据。
    pub fn take(&mut self, frames: usize, out: &mut [f32]) -> bool {
        debug_assert_eq!(out.len(), frames * self.channels);

        self.asrc.set_drift(self.clock.drift());
        let full = self.asrc.take(frames, out);

        let gain = if self.muted { 0.0 } else { self.gain };
        for sample in out.iter_mut() {
            *sample *= gain;
            self.peak = self.peak.max(sample.abs());
        }
        full
    }
}

/// 多路混音器：固定帧长输出，各路独立 gain/mute。
pub struct Mixer {
    lanes: BTreeMap<u64, SessionLane>,
    channels: usize,
    sample_rate: usize,
    tick_frames: usize,
    scratch: Vec<f32>,
    mixed: Vec<f32>,
    /// 触发软限幅的样本数，用于诊断。
    pub limiter_hits: u64,
    /// 诊断落盘；只有设置了 `ANDROIDMIC_MIX_DUMP` 才存在。
    dump: Option<MixDump>,
}

impl Mixer {
    pub fn new(channels: usize, sample_rate: usize) -> Self {
        let channels = channels.max(1);
        let sample_rate = sample_rate.max(1);
        let tick_frames = (sample_rate * MIX_TICK_MS as usize / 1000).max(1);
        Self {
            lanes: BTreeMap::new(),
            channels,
            sample_rate,
            tick_frames,
            scratch: vec![0.0; tick_frames * channels],
            mixed: vec![0.0; tick_frames * channels],
            limiter_hits: 0,
            dump: None,
        }
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn tick_frames(&self) -> usize {
        self.tick_frames
    }

    pub fn lane_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.lanes.keys().copied()
    }

    pub fn has_lane(&self, id: u64) -> bool {
        self.lanes.contains_key(&id)
    }

    pub fn ensure_lane(&mut self, id: u64) -> &mut SessionLane {
        let channels = self.channels;
        let sample_rate = self.sample_rate;
        self.lanes
            .entry(id)
            .or_insert_with(|| SessionLane::new(channels, sample_rate))
    }

    pub fn lane_mut(&mut self, id: u64) -> Option<&mut SessionLane> {
        self.lanes.get_mut(&id)
    }

    pub fn remove_lane(&mut self, id: u64) -> bool {
        self.lanes.remove(&id).is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.lanes.is_empty()
    }

    pub fn clear(&mut self) {
        self.lanes.clear();
    }

    /// 启用诊断落盘；只由 `TcpStreamer` 在设置了 `ANDROIDMIC_MIX_DUMP` 时调用。
    pub fn enable_dump(&mut self, dump: MixDump) {
        self.dump = Some(dump);
    }

    /// 记录 lane 与手机身份的对应关系，落进 dump 的 meta.json。
    pub fn set_dump_lane_info(&mut self, id: u64, client_id: &str, name: &str) {
        if let Some(dump) = self.dump.as_mut() {
            dump.set_lane_info(id, client_id, name);
        }
    }

    /// 取各 lane 自上次读取以来的峰值并清零；按固定节奏调用即可得到区间最大值。
    pub fn take_levels(&mut self) -> Vec<(u64, f32)> {
        self.lanes
            .iter_mut()
            .map(|(id, lane)| (*id, lane.take_peak()))
            .collect()
    }

    /// 混合一个默认 tick（10 ms）的音频。
    pub fn mix(&mut self) -> &[f32] {
        self.mix_frames(self.tick_frames)
    }

    /// 混合 `frames` 帧音频。调用方按真实流逝时间计算帧数，避免定时器抖动
    /// 造成输出速率低于实时（那样会持续丢帧）。
    pub fn mix_frames(&mut self, frames: usize) -> &[f32] {
        let frames = frames.max(1);
        let samples = frames * self.channels;
        self.scratch.resize(samples, 0.0);
        self.mixed.resize(samples, 0.0);
        self.mixed.fill(0.0);

        for (id, lane) in self.lanes.iter_mut() {
            lane.take(frames, &mut self.scratch);
            if let Some(dump) = self.dump.as_mut() {
                dump.write_lane(*id, &self.scratch);
            }
            for (out, sample) in self.mixed.iter_mut().zip(self.scratch.iter()) {
                *out += *sample;
            }
        }

        for sample in &mut self.mixed {
            let limited = soft_limit(*sample);
            if limited != *sample {
                self.limiter_hits += 1;
            }
            *sample = limited;
        }

        if let Some(dump) = self.dump.as_mut() {
            // 导出的是听众实际拿到的数据（限幅之后）。
            dump.write_mixed(&self.mixed);
            dump.tick(frames);
        }

        &self.mixed
    }
}

/// 把未交错的声道数据转成交错样本；手机声道少于输出声道时复制最后一路，
/// 与单路路径的 `write_buffer` 行为保持一致。
pub fn interleave(buffer: &[Vec<f32>], channels: usize) -> Vec<f32> {
    let channels = channels.max(1);
    if buffer.is_empty() {
        return Vec::new();
    }
    if channels == 1 {
        return buffer[0].clone();
    }
    let frames = buffer[0].len();
    let last_channel = buffer.len() - 1;
    let mut out = Vec::with_capacity(frames * channels);
    for frame in 0..frames {
        for channel in 0..channels {
            out.push(buffer[channel.min(last_channel)][frame]);
        }
    }
    out
}

/// 软限幅：拐点以下原样通过，以上逐渐压缩到 1.0，避免多路叠加削顶。
pub fn soft_limit(sample: f32) -> f32 {
    let level = sample.abs();
    if level <= LIMIT_KNEE {
        return sample;
    }
    let over = (level - LIMIT_KNEE) / (1.0 - LIMIT_KNEE);
    let shaped = LIMIT_KNEE + (1.0 - LIMIT_KNEE) * over.tanh();
    sample.signum() * shaped.min(1.0)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::audio::asrc::TARGET_MS;

    /// 目标水位的帧数；lane 需要先攒够它才会出声。
    const PRE: usize = 48_000 * TARGET_MS / 1000;

    fn mono_mixer() -> Mixer {
        Mixer::new(1, 48_000)
    }

    #[test]
    fn two_lanes_sum() {
        let mut mixer = mono_mixer();
        mixer.ensure_lane(1).push(&vec![0.25; PRE + 480]);
        mixer.ensure_lane(2).push(&vec![0.25; PRE + 480]);

        let out = mixer.mix().to_vec();

        assert_eq!(out.len(), 480);
        assert!((out[0] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn soft_limiter_keeps_sum_below_one() {
        let mut mixer = mono_mixer();
        mixer.ensure_lane(1).push(&vec![0.9; PRE + 480]);
        mixer.ensure_lane(2).push(&vec![0.9; PRE + 480]);

        let out = mixer.mix().to_vec();

        assert!(out[0] < 1.0, "peak must not clip: {}", out[0]);
        assert!(out[0] > 0.9, "limiter must not mute the sum: {}", out[0]);
        assert!(mixer.limiter_hits > 0);
    }

    #[test]
    fn missing_lane_is_silence() {
        let mut mixer = mono_mixer();
        mixer.ensure_lane(1).push(&vec![0.4; PRE + 480]);

        let out = mixer.mix().to_vec();

        assert!((out[0] - 0.4).abs() < 1e-6);
    }

    #[test]
    fn gain_and_mute_apply_per_lane() {
        let mut mixer = mono_mixer();
        mixer.ensure_lane(1).push(&vec![0.2; PRE + 480]);
        mixer.ensure_lane(1).set_gain(2.0);
        mixer.ensure_lane(2).push(&vec![0.2; PRE + 480]);
        mixer.ensure_lane(2).set_muted(true);

        let out = mixer.mix().to_vec();

        assert!((out[0] - 0.4).abs() < 1e-6);
    }

    #[test]
    fn backlog_trims_to_target() {
        let mut lane = SessionLane::new(1, 48_000);
        lane.push(&vec![0.1; 48_000 * 200 / 1000]);

        // 200 ms 超过 150 ms 上限，丢到 60 ms 目标水位。
        assert_eq!(lane.buffered_frames(), PRE);
        assert_eq!(
            lane.dropped_frames(),
            (48_000 * (200 - TARGET_MS) / 1000) as u64
        );
    }

    #[test]
    fn lane_waits_for_prefill_before_playing() {
        let mut lane = SessionLane::new(1, 48_000);
        lane.push(&vec![0.5; 480]);

        let mut out = vec![1.0; 480];
        assert!(!lane.take(480, &mut out));
        assert!(out.iter().all(|sample| *sample == 0.0));

        lane.push(&vec![0.5; PRE - 480]);
        assert!(lane.take(480, &mut out));
        assert!(out.iter().all(|sample| (*sample - 0.5).abs() < 1e-6));
    }

    #[test]
    fn underrun_outputs_silence_and_recovers() {
        let mut lane = SessionLane::new(2, 48_000);
        let stereo = vec![0.25; PRE * 2];
        lane.push(&stereo);

        let mut out = vec![0.0; 480 * 2];
        assert!(lane.take(480, &mut out));

        let mut drained = false;
        for _ in 0..40 {
            if !lane.take(480, &mut out) {
                drained = true;
                break;
            }
        }
        assert!(drained);
        assert_eq!(*out.last().unwrap_or(&1.0), 0.0);
        assert!(lane.underrun_frames() > 0);

        lane.push(&stereo);
        assert!(lane.take(480, &mut out));
        assert!(out.iter().all(|sample| (*sample - 0.25).abs() < 1e-6));
    }

    #[test]
    fn timed_push_fills_lost_packets() {
        let mut lane = SessionLane::new(1, 48_000);
        let start = Instant::now();
        lane.push_timed(
            &vec![0.5; 960],
            PacketTiming {
                seq: 1,
                capture_ts_ns: 1_000_000_000,
            },
            start,
        );
        // seq 1 -> 3：中间丢了一个包，按当前包长补静音。
        lane.push_timed(
            &vec![0.5; 960],
            PacketTiming {
                seq: 3,
                capture_ts_ns: 1_040_000_000,
            },
            start + Duration::from_millis(40),
        );

        assert_eq!(lane.buffered_frames(), 960 * 3);
        assert_eq!(lane.gap_filled_frames(), 960);
    }

    #[test]
    fn removal_drops_the_lane() {
        let mut mixer = mono_mixer();
        mixer.ensure_lane(7);
        assert!(mixer.has_lane(7));

        assert!(mixer.remove_lane(7));
        assert!(!mixer.has_lane(7));
        assert!(mixer.is_empty());
    }

    #[test]
    fn interleave_keeps_channel_order() {
        let left = vec![1.0, 2.0];
        let right = vec![3.0, 4.0];

        assert_eq!(interleave(&[left, right], 2), vec![1.0, 3.0, 2.0, 4.0]);
        assert_eq!(interleave(&[vec![5.0]], 1), vec![5.0]);
    }

    #[test]
    fn interleave_repeats_last_channel_when_input_is_mono() {
        // 与单路路径一致：手机单声道输出到立体声时复制到两个声道。
        assert_eq!(interleave(&[vec![1.0, 2.0]], 2), vec![1.0, 1.0, 2.0, 2.0]);
    }

    #[test]
    fn levels_track_peaks_after_gain_and_reset_on_read() {
        let mut mixer = mono_mixer();
        mixer.ensure_lane(1).push(&vec![0.2; PRE + 480]);
        mixer.ensure_lane(1).set_gain(1.5);
        mixer.ensure_lane(2).push(&vec![0.4; PRE + 480]);
        mixer.ensure_lane(2).set_muted(true);

        mixer.mix();

        let levels = mixer.take_levels();
        let peak_of = |id: u64| {
            levels
                .iter()
                .find(|(lane, _)| *lane == id)
                .map(|(_, peak)| *peak)
                .unwrap()
        };
        assert!((peak_of(1) - 0.3).abs() < 1e-6);
        assert_eq!(peak_of(2), 0.0);

        // 读取即清零：没有新音频时不重复上报旧峰值。
        assert!(mixer.take_levels().iter().all(|(_, peak)| *peak == 0.0));
    }

    #[test]
    fn levels_cover_all_channels() {
        let mut mixer = Mixer::new(2, 48_000);
        let mut samples = vec![0.1; PRE * 2];
        samples[10] = -0.8;
        samples[11] = 0.2;
        samples[12] = -0.3;
        mixer.ensure_lane(1).push(&samples);

        mixer.mix();

        let levels = mixer.take_levels();
        assert!((levels[0].1 - 0.8).abs() < 1e-6);
    }

    #[test]
    fn empty_mixer_outputs_silence() {
        let mut mixer = mono_mixer();

        let out = mixer.mix().to_vec();

        assert_eq!(out.len(), 480);
        assert!(out.iter().all(|sample| *sample == 0.0));
    }
}
