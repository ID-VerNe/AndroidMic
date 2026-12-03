//! 多路实时混音（P1 MVP）。
//!
//! 每个 session 一条 [`SessionLane`]：上游已经把音频解码、降噪并重采样到输出
//! 格式，这里只负责缓冲、按水位校正手机与声卡之间的时钟差，以及给混音器提供
//! 固定帧长。所有 lane 的帧在 [`Mixer::mix`] 中求和并软限幅。

use std::collections::{BTreeMap, VecDeque};

/// 混音 tick 周期（毫秒）。
pub const MIX_TICK_MS: u64 = 10;

/// 缓冲水位目标，单位毫秒。
const TARGET_MS: usize = 60;
/// 允许的最高水位；超过后丢弃到目标水位（手机时钟偏快）。
const MAX_MS: usize = 150;
/// 最低水位；低于后插入一帧（手机时钟偏慢），避免每个 tick 都欠载。
const MIN_MS: usize = 15;

/// 软限幅的拐点：低于它的样本原样通过。
const LIMIT_KNEE: f32 = 0.7;

/// 一路输入的重采样后缓冲，样本按输出声道交错。
pub struct SessionLane {
    channels: usize,
    sample_rate: usize,
    buffer: VecDeque<f32>,
    gain: f32,
    muted: bool,
    /// 水位校正统计：丢弃/补齐的帧数。
    pub dropped_frames: u64,
    pub inserted_frames: u64,
    /// 自上次读取以来的峰值（已应用 gain/mute）。
    peak: f32,
}

impl SessionLane {
    pub fn new(channels: usize, sample_rate: usize) -> Self {
        Self {
            channels: channels.max(1),
            sample_rate: sample_rate.max(1),
            buffer: VecDeque::new(),
            gain: 1.0,
            muted: false,
            dropped_frames: 0,
            inserted_frames: 0,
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
        self.buffer.len() / self.channels
    }

    /// 写入一包已转换到输出格式的交错样本。
    pub fn push(&mut self, interleaved: &[f32]) {
        self.buffer.extend(interleaved.iter().copied());
        self.trim();
    }

    /// 水位过高时丢弃最旧的音频，回到目标水位。
    fn trim(&mut self) {
        let max = self.ms_to_frames(MAX_MS);
        let target = self.ms_to_frames(TARGET_MS);
        let buffered = self.buffered_frames();
        if buffered > max {
            let drop = buffered - target;
            self.buffer.drain(..drop * self.channels);
            self.dropped_frames += drop as u64;
        }
    }

    /// 取 `frames` 帧到 `out`（长度必须是 `frames * channels`）；不足补静音，
    /// 低于最低水位时先插入一帧。返回本 tick 是否拿满了数据。
    pub fn take(&mut self, frames: usize, out: &mut [f32]) -> bool {
        debug_assert_eq!(out.len(), frames * self.channels);

        if self.buffered_frames() < self.ms_to_frames(MIN_MS) {
            self.insert_one_frame();
        }

        let available = self.buffered_frames().min(frames);
        let gain = if self.muted { 0.0 } else { self.gain };
        for sample in out.iter_mut().take(available * self.channels) {
            let value = self.buffer.pop_front().unwrap_or(0.0) * gain;
            *sample = value;
            self.peak = self.peak.max(value.abs());
        }
        for sample in out.iter_mut().skip(available * self.channels) {
            *sample = 0.0;
        }
        available == frames
    }

    /// 复制最后一帧，补上手机时钟偏慢造成的缺口。
    fn insert_one_frame(&mut self) {
        let last: Vec<f32> = if self.buffer.is_empty() {
            vec![0.0; self.channels]
        } else {
            self.buffer
                .iter()
                .rev()
                .take(self.channels)
                .rev()
                .copied()
                .collect()
        };
        self.buffer.extend(last);
        self.inserted_frames += 1;
    }

    fn ms_to_frames(&self, ms: usize) -> usize {
        (self.sample_rate * ms / 1000).max(1)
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

        for lane in self.lanes.values_mut() {
            lane.take(frames, &mut self.scratch);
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
    use super::*;

    fn mono_mixer() -> Mixer {
        Mixer::new(1, 48_000)
    }

    #[test]
    fn two_lanes_sum() {
        let mut mixer = mono_mixer();
        mixer.ensure_lane(1).push(&vec![0.25; 480]);
        mixer.ensure_lane(2).push(&vec![0.25; 480]);

        let out = mixer.mix().to_vec();

        assert_eq!(out.len(), 480);
        assert!((out[0] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn soft_limiter_keeps_sum_below_one() {
        let mut mixer = mono_mixer();
        mixer.ensure_lane(1).push(&vec![0.9; 480]);
        mixer.ensure_lane(2).push(&vec![0.9; 480]);

        let out = mixer.mix().to_vec();

        assert!(out[0] < 1.0, "peak must not clip: {}", out[0]);
        assert!(out[0] > 0.9, "limiter must not mute the sum: {}", out[0]);
        assert!(mixer.limiter_hits > 0);
    }

    #[test]
    fn missing_lane_is_silence() {
        let mut mixer = mono_mixer();
        mixer.ensure_lane(1).push(&vec![0.4; 480]);

        let out = mixer.mix().to_vec();

        assert!((out[0] - 0.4).abs() < 1e-6);
    }

    #[test]
    fn gain_and_mute_apply_per_lane() {
        let mut mixer = mono_mixer();
        mixer.ensure_lane(1).push(&vec![0.2; 480]);
        mixer.ensure_lane(1).set_gain(2.0);
        mixer.ensure_lane(2).push(&vec![0.2; 480]);
        mixer.ensure_lane(2).set_muted(true);

        let out = mixer.mix().to_vec();

        assert!((out[0] - 0.4).abs() < 1e-6);
    }

    #[test]
    fn overflow_trims_to_target() {
        let mut lane = SessionLane::new(1, 48_000);
        lane.push(&vec![0.1; 48_000 * 200 / 1000]);

        // 200 ms 超过 150 ms 上限，丢到 60 ms 目标水位。
        assert_eq!(lane.buffered_frames(), 48_000 * TARGET_MS / 1000);
        assert_eq!(
            lane.dropped_frames,
            (48_000 * (200 - TARGET_MS) / 1000) as u64
        );
    }

    #[test]
    fn underflow_inserts_one_frame() {
        let mut lane = SessionLane::new(2, 48_000);
        lane.push(&[0.5, -0.5, 0.5, -0.5]);

        let mut out = vec![0.0; 480 * 2];
        let full = lane.take(480, &mut out);

        assert!(!full);
        assert_eq!(lane.inserted_frames, 1);
        // 已有一帧 + 复制的一帧，随后全部补零。
        assert_eq!(&out[..6], &[0.5, -0.5, 0.5, -0.5, 0.5, -0.5]);
        assert!(out[6..].iter().all(|sample| *sample == 0.0));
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
        mixer.ensure_lane(1).push(&vec![0.2; 480]);
        mixer.ensure_lane(1).set_gain(1.5);
        mixer.ensure_lane(2).push(&vec![0.4; 480]);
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
        mixer.ensure_lane(1).push(&[0.1, -0.8, 0.2, -0.3]);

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
