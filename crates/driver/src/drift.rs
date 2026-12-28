//! Adaptive clock-drift compensation and 4-point Cubic Hermite resampler for split WASAPI I/O.
//!
//! When capture and render run on independent WASAPI endpoints (and therefore potentially
//! independent hardware crystals or asynchronous Shared-mode timers), a small clock mismatch
//! (typically 20–500 ppm) will eventually cause the lock-free capture ring buffer to either
//! overflow or underrun.
//!
//! This module regulates the capture ring fill level around a low-latency target using a
//! critically damped PI control loop preceded by a short 1-pole low-pass filter, driving a
//! zero-allocation 4-point Catmull-Rom (Cubic Hermite) resampler on the render thread.
//!
//! Hot-path invariants:
//! - Zero heap allocations in [`CaptureDriftCompensator::process`].
//! - Lock-free reads from `rtrb::Consumer<f32>`.
//! - Sub-sample continuous fill measurement for jitter immunity.

use rtrb::Consumer;

/// Natural loop frequency (Hz) of the critically damped PI controller.
/// 0.03 Hz (~20–25 s settling time) tracks crystal mismatches up to ±10,000 ppm while keeping
/// packet-quantization pitch ripple well below 1 cent (inaudible).
const LOOP_BANDWIDTH_HZ: f64 = 0.03;
/// Damping ratio (`1.0` = critically damped, no overshoot/hunting).
const LOOP_DAMPING: f64 = 1.0;
/// Time constant (seconds) of the pre-PI 1-pole low-pass filter on measured fill level.
/// Cutoff (~0.32 Hz) is >10× above `LOOP_BANDWIDTH_HZ`, preserving >80° phase margin.
const FILL_LPF_TAU_SECS: f64 = 0.50;
/// Maximum rate deviation from unity (`±0.01` = ±10,000 ppm = ±1%).
const MAX_RATIO_OFFSET: f64 = 0.01;
/// Number of frames stored in the circular Cubic Hermite interpolation window.
const WINDOW_FRAMES: usize = 4;

/// Computes the recommended capture ring capacity (in frames) for the given stream parameters.
/// Guarantees at least 8× the larger quantum and at least 100 ms (minimum 4096 frames).
pub fn recommended_ring_frames(
    sample_rate: u32,
    asio_frames: usize,
    capture_period_frames: usize,
) -> usize {
    let quantum = asio_frames.max(capture_period_frames).max(1);
    let min_100ms = (sample_rate as usize / 10).max(4096);
    (quantum * 8).max(min_100ms)
}

/// Computes the low-latency target fill level (in frames) for the capture ring buffer.
/// Centered at `2 * max(asio_frames, capture_period_frames)` so one full period of OS scheduling
/// jitter fits below target without underrunning.
pub fn recommended_target_frames(
    asio_frames: usize,
    capture_period_frames: usize,
    ring_capacity_frames: usize,
) -> usize {
    let quantum = asio_frames.max(capture_period_frames).max(1);
    let min_target = asio_frames.saturating_add(WINDOW_FRAMES);
    let max_target = (ring_capacity_frames / 2).max(min_target);
    (quantum * 2).clamp(min_target, max_target)
}

/// Outcome returned from [`CaptureDriftCompensator::process`] for telemetry and xrun tracking.
#[derive(Debug, Clone, Copy)]
pub struct ProcessStats {
    /// Instantaneous capture ring fill ratio in `[0.0, 1.0]`.
    pub ring_fill_ratio: f32,
    /// Current resampling ratio (`input_frames / output_frames`, `1.0` when bypassed or locked).
    pub ratio: f64,
    /// `true` if a capture underrun or emergency overflow drop occurred on this block.
    pub xrun: bool,
}

/// Zero-allocation adaptive capture drift compensator for the real-time render thread.
pub struct CaptureDriftCompensator {
    channels: usize,
    asio_frames: usize,
    ring_capacity_frames: usize,
    target_frames: usize,
    max_safe_frames: usize,
    enabled: bool,

    // PI controller coefficients
    kp: f64,
    ki: f64,
    dt_block: f64,
    lpf_alpha: f64,

    // Controller state
    primed: bool,
    bypass_seen_audio: bool,
    smoothed_fill: f64,
    integrator: f64,
    ratio: f64,

    // Circular 4-frame interpolation window (pre-allocated)
    hist: Vec<f32>,
    head: usize,
    phase: f64,
    pending_pull: usize,
}

impl CaptureDriftCompensator {
    /// Pre-allocates all state before the real-time audio loop begins.
    pub fn new(
        channels: usize,
        sample_rate: u32,
        asio_frames: usize,
        capture_period_frames: usize,
        ring_capacity_frames: usize,
        enabled: bool,
    ) -> Self {
        let channels = channels.max(1);
        let asio_frames = asio_frames.max(1);
        let quantum = asio_frames.max(capture_period_frames).max(1);
        let target_frames =
            recommended_target_frames(asio_frames, capture_period_frames, ring_capacity_frames);
        let max_safe_frames = ring_capacity_frames
            .saturating_sub(quantum)
            .max(target_frames.saturating_add(asio_frames));

        let fs = (sample_rate.max(1)) as f64;
        let dt_block = (asio_frames as f64) / fs;
        let omega_n = 2.0 * std::f64::consts::PI * LOOP_BANDWIDTH_HZ;
        let kp = (2.0 * LOOP_DAMPING * omega_n) / fs;
        let ki = (omega_n * omega_n) / fs;
        let lpf_alpha = 1.0 - (-dt_block / FILL_LPF_TAU_SECS).exp();

        Self {
            channels,
            asio_frames,
            ring_capacity_frames: ring_capacity_frames.max(1),
            target_frames,
            max_safe_frames,
            enabled,
            kp,
            ki,
            dt_block,
            lpf_alpha,
            primed: false,
            bypass_seen_audio: false,
            smoothed_fill: target_frames as f64,
            integrator: 0.0,
            ratio: 1.0,
            hist: vec![0.0; WINDOW_FRAMES * channels],
            head: 0,
            phase: 0.0,
            pending_pull: 0,
        }
    }

    pub fn target_frames(&self) -> usize {
        self.target_frames
    }

    pub fn current_ratio(&self) -> f64 {
        self.ratio
    }

    /// Consumes captured frames from `consumer` and writes exactly `asio_frames * channels`
    /// output samples via `write_sample(frame_idx, channel_idx, sample)`.
    ///
    /// Performs zero heap allocations and zero locks.
    pub fn process<F>(&mut self, consumer: &mut Consumer<f32>, mut write_sample: F) -> ProcessStats
    where
        F: FnMut(usize, usize, f32),
    {
        let cap_samples = consumer.buffer().capacity().max(1);
        let avail_samples = consumer.slots();
        let ring_fill_ratio = (avail_samples as f32 / cap_samples as f32).clamp(0.0, 1.0);

        if !self.enabled {
            return self.process_bypass(consumer, ring_fill_ratio, &mut write_sample);
        }

        let avail_frames = avail_samples / self.channels;
        // Wait until the ring holds `target_frames + asio_frames` so consuming the first block
        // (+ 3-frame Hermite window seed) lands right on `target_frames` with minimal transient.
        let prime_threshold = self.target_frames.saturating_add(self.asio_frames);

        // 1. Initial priming (or re-priming after an underrun).
        if !self.primed {
            if avail_frames < prime_threshold {
                self.write_silence(0, &mut write_sample);
                return ProcessStats {
                    ring_fill_ratio,
                    ratio: self.ratio,
                    xrun: false,
                };
            }

            // If capture accumulated a backlog before render started, trim oldest frames down
            // to `prime_threshold + 3` so startup latency and PI error start near zero.
            let ideal_start = prime_threshold.saturating_add(WINDOW_FRAMES - 1);
            if avail_frames > ideal_start {
                let drop_frames = avail_frames - ideal_start;
                discard_frames(consumer, drop_frames, self.channels);
            }

            if !self.seed_window_from_silence(consumer) {
                self.write_silence(0, &mut write_sample);
                return ProcessStats {
                    ring_fill_ratio,
                    ratio: self.ratio,
                    xrun: false,
                };
            }

            self.smoothed_fill = self.target_frames as f64;
            self.primed = true;
        }

        let mut xrun = false;

        // 2. Emergency overflow guard: if an OS stall caused the ring to approach 100%,
        //    snap back to `prime_threshold` rather than letting the capture thread drop packets.
        let mut current_avail_frames = consumer.slots() / self.channels;
        if current_avail_frames > self.max_safe_frames {
            let drop_frames = current_avail_frames.saturating_sub(prime_threshold);
            discard_frames(consumer, drop_frames, self.channels);
            if self.seed_window_from_consumer(consumer) {
                current_avail_frames = consumer.slots() / self.channels;
                self.smoothed_fill = self.target_frames as f64;
            } else {
                self.reset_to_reprime();
                self.write_silence(0, &mut write_sample);
                return ProcessStats {
                    ring_fill_ratio,
                    ratio: self.ratio,
                    xrun: true,
                };
            }
            xrun = true;
        }

        // 3. Lock a single contiguous/split read chunk covering all frames this block may pull.
        let max_pull_frames = self.pending_pull
            + ((self.phase + self.ratio * (self.asio_frames as f64)).ceil() as usize)
            + 1;
        let lock_frames = current_avail_frames.min(max_pull_frames);
        let lock_samples = lock_frames * self.channels;

        let mut underrun = false;
        if lock_samples > 0 {
            if let Ok(chunk) = consumer.read_chunk(lock_samples) {
                let (s1, s2) = chunk.as_slices();
                let mut consumed_frames = 0usize;

                for frame in 0..self.asio_frames {
                    // Pull any pending input frames needed before interpolating this output frame.
                    while self.pending_pull > 0 {
                        if consumed_frames >= lock_frames {
                            underrun = true;
                            break;
                        }
                        self.push_frame_from_slices(s1, s2, consumed_frames);
                        consumed_frames += 1;
                        self.pending_pull -= 1;
                    }

                    if underrun {
                        self.write_silence(frame, &mut write_sample);
                        break;
                    }

                    let t = self.phase as f32;
                    let i0 = self.head * self.channels;
                    let i1 = ((self.head + 1) & 3) * self.channels;
                    let i2 = ((self.head + 2) & 3) * self.channels;
                    let i3 = ((self.head + 3) & 3) * self.channels;

                    for ch in 0..self.channels {
                        let out = cubic_hermite(
                            self.hist[i0 + ch],
                            self.hist[i1 + ch],
                            self.hist[i2 + ch],
                            self.hist[i3 + ch],
                            t,
                        );
                        write_sample(frame, ch, out);
                    }

                    self.phase += self.ratio;
                    let step = self.phase.floor() as usize;
                    self.phase -= step as f64;
                    self.pending_pull = step;
                }

                chunk.commit(consumed_frames * self.channels);
            } else {
                underrun = true;
                self.write_silence(0, &mut write_sample);
            }
        } else if self.pending_pull > 0 || self.asio_frames > 1 {
            underrun = true;
            self.write_silence(0, &mut write_sample);
        } else {
            // Edge case: asio_frames == 1 and pending_pull == 0 can still emit from `hist`.
            let t = self.phase as f32;
            let i0 = self.head * self.channels;
            let i1 = ((self.head + 1) & 3) * self.channels;
            let i2 = ((self.head + 2) & 3) * self.channels;
            let i3 = ((self.head + 3) & 3) * self.channels;
            for ch in 0..self.channels {
                let out = cubic_hermite(
                    self.hist[i0 + ch],
                    self.hist[i1 + ch],
                    self.hist[i2 + ch],
                    self.hist[i3 + ch],
                    t,
                );
                write_sample(0, ch, out);
            }
            self.phase += self.ratio;
            let step = self.phase.floor() as usize;
            self.phase -= step as f64;
            self.pending_pull = step;
        }

        if underrun {
            self.reset_to_reprime();
            xrun = true;
        } else {
            // 4. Measure post-consume sub-sample residual fill and update LPF + PI controller
            //    so the ring stays centered at `target_frames` in reserve for the next block.
            let post_avail_frames = consumer.slots() / self.channels;
            let effective_fill =
                (post_avail_frames as f64) - (self.pending_pull as f64) - self.phase;
            self.smoothed_fill += self.lpf_alpha * (effective_fill - self.smoothed_fill);
            let error = self.smoothed_fill - (self.target_frames as f64);

            let max_int = if self.ki > 0.0 {
                MAX_RATIO_OFFSET / self.ki
            } else {
                0.0
            };
            let candidate_int = (self.integrator + error * self.dt_block).clamp(-max_int, max_int);
            let raw_delta = self.kp * error + self.ki * candidate_int;
            // Conditional integration (anti-windup) when output saturates.
            if raw_delta.abs() <= MAX_RATIO_OFFSET
                || (raw_delta > MAX_RATIO_OFFSET && error < 0.0)
                || (raw_delta < -MAX_RATIO_OFFSET && error > 0.0)
            {
                self.integrator = candidate_int;
            }
            let delta = (self.kp * error + self.ki * self.integrator)
                .clamp(-MAX_RATIO_OFFSET, MAX_RATIO_OFFSET);
            self.ratio = 1.0 + delta;
        }

        let updated_ratio =
            (consumer.slots() as f32 / (self.ring_capacity_frames * self.channels) as f32)
                .clamp(0.0, 1.0);

        ProcessStats {
            ring_fill_ratio: updated_ratio,
            ratio: self.ratio,
            xrun,
        }
    }

    fn process_bypass<F>(
        &mut self,
        consumer: &mut Consumer<f32>,
        ring_fill_ratio: f32,
        write_sample: &mut F,
    ) -> ProcessStats
    where
        F: FnMut(usize, usize, f32),
    {
        let needed = self.asio_frames * self.channels;
        if let Ok(chunk) = consumer.read_chunk(needed) {
            let (s1, s2) = chunk.as_slices();
            let mut s_idx = 0usize;
            for frame in 0..self.asio_frames {
                for ch in 0..self.channels {
                    let sample = if s_idx < s1.len() {
                        s1[s_idx]
                    } else {
                        s2[s_idx - s1.len()]
                    };
                    s_idx += 1;
                    write_sample(frame, ch, sample);
                }
            }
            chunk.commit_all();
            self.bypass_seen_audio = true;
            ProcessStats {
                ring_fill_ratio,
                ratio: 1.0,
                xrun: false,
            }
        } else {
            self.write_silence(0, write_sample);
            ProcessStats {
                ring_fill_ratio,
                ratio: 1.0,
                xrun: self.bypass_seen_audio,
            }
        }
    }

    /// Seeds `hist` as `[0, x[0], x[1], x[2]]` so the very first output sample at `t = 0`
    /// evaluates to `x[0]` with zero skipped capture frames.
    fn seed_window_from_silence(&mut self, consumer: &mut Consumer<f32>) -> bool {
        let needed_samples = (WINDOW_FRAMES - 1) * self.channels;
        let Ok(chunk) = consumer.read_chunk(needed_samples) else {
            return false;
        };
        let (s1, s2) = chunk.as_slices();
        self.hist.fill(0.0);
        self.head = 0;
        self.phase = 0.0;
        self.pending_pull = 0;

        for slot in 1..WINDOW_FRAMES {
            let base = slot * self.channels;
            let src_frame = slot - 1;
            for ch in 0..self.channels {
                let idx = src_frame * self.channels + ch;
                self.hist[base + ch] = slice_pair_get(s1, s2, idx);
            }
        }
        chunk.commit_all();
        true
    }

    /// Seeds all 4 slots of `hist` directly from `consumer` (used after an overflow trim).
    fn seed_window_from_consumer(&mut self, consumer: &mut Consumer<f32>) -> bool {
        let needed_samples = WINDOW_FRAMES * self.channels;
        let Ok(chunk) = consumer.read_chunk(needed_samples) else {
            return false;
        };
        let (s1, s2) = chunk.as_slices();
        self.head = 0;
        self.phase = 0.0;
        self.pending_pull = 0;

        for slot in 0..WINDOW_FRAMES {
            let base = slot * self.channels;
            for ch in 0..self.channels {
                let idx = slot * self.channels + ch;
                self.hist[base + ch] = slice_pair_get(s1, s2, idx);
            }
        }
        chunk.commit_all();
        true
    }

    fn reset_to_reprime(&mut self) {
        self.primed = false;
        self.hist.fill(0.0);
        self.head = 0;
        self.phase = 0.0;
        self.pending_pull = 0;
        self.smoothed_fill = self.target_frames as f64;
        // Keep `integrator` (the learned hardware clock offset) so recovery immediately tracks
        // at the right speed instead of re-learning from scratch.
    }

    #[inline]
    fn push_frame_from_slices(&mut self, s1: &[f32], s2: &[f32], frame_idx: usize) {
        let dst_base = self.head * self.channels;
        let src_base = frame_idx * self.channels;
        for ch in 0..self.channels {
            self.hist[dst_base + ch] = slice_pair_get(s1, s2, src_base + ch);
        }
        self.head = (self.head + 1) & 3;
    }

    #[inline]
    fn write_silence<F>(&self, start_frame: usize, write_sample: &mut F)
    where
        F: FnMut(usize, usize, f32),
    {
        for frame in start_frame..self.asio_frames {
            for ch in 0..self.channels {
                write_sample(frame, ch, 0.0);
            }
        }
    }
}

#[inline]
fn slice_pair_get(s1: &[f32], s2: &[f32], idx: usize) -> f32 {
    if idx < s1.len() {
        s1[idx]
    } else {
        s2[idx - s1.len()]
    }
}

/// Discards `frames` interleaved frames from `consumer` without heap allocation.
fn discard_frames(consumer: &mut Consumer<f32>, frames: usize, channels: usize) {
    let to_drop = (frames * channels).min(consumer.slots());
    if to_drop > 0
        && let Ok(chunk) = consumer.read_chunk(to_drop)
    {
        chunk.commit_all();
    }
}

/// 4-point Catmull-Rom (3rd-order Cubic Hermite) interpolator for `t` in `[0.0, 1.0)`.
/// Evaluates identically to `y1` at `t == 0.0` and `y2` at `t == 1.0`.
#[inline]
pub fn cubic_hermite(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let c0 = y1;
    let c1 = 0.5 * (y2 - y0);
    let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
    ((c3 * t + c2) * t + c1) * t + c0
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtrb::RingBuffer;

    struct SimResult {
        comp: CaptureDriftCompensator,
        producer_xruns: usize,
        consumer_xruns: usize,
        mean_ratio: f64,
        max_ratio_dev: f64,
        mean_fill_frames: f64,
        excess_step: f64,
    }

    /// Helper simulating a capture producer running at `(1 + drift_ppm * 1e-6)` relative to the
    /// render consumer for `seconds` of audio, feeding a 1 kHz stereo sine wave.
    fn run_drift_simulation(
        sample_rate: u32,
        asio_frames: usize,
        capture_period: usize,
        drift_ppm: f64,
        seconds: f64,
        enabled: bool,
    ) -> SimResult {
        let channels = 2usize;
        let ring_frames = recommended_ring_frames(sample_rate, asio_frames, capture_period);
        let (mut producer, mut consumer) = RingBuffer::<f32>::new(ring_frames * channels);
        let mut comp = CaptureDriftCompensator::new(
            channels,
            sample_rate,
            asio_frames,
            capture_period,
            ring_frames,
            enabled,
        );

        let total_blocks = ((seconds * sample_rate as f64) / asio_frames as f64).round() as usize;
        let true_ratio = 1.0 + drift_ppm * 1e-6;
        let mut cap_accum = 0.0_f64;
        let mut cap_sample_idx = 0u64;
        let mut producer_xruns = 0usize;
        let mut consumer_xruns = 0usize;

        let freq = 1000.0_f64;
        let mut out_block = vec![0.0_f32; asio_frames * channels];

        // Measure steady-state ratio, fill, and waveform continuity over the final 5 seconds.
        let eval_blocks = (5 * sample_rate as usize) / asio_frames;
        let check_start_block = total_blocks.saturating_sub(eval_blocks);
        let mut ratio_sum = 0.0_f64;
        let mut fill_sum = 0.0_f64;
        let mut eval_count = 0usize;
        let mut max_ratio_dev = 0.0_f64;

        let mut prev_l = 0.0_f32;
        let mut prev_l_valid = false;
        let mut max_step_err = 0.0_f64;
        let expected_max_step =
            2.0 * std::f64::consts::PI * freq * true_ratio / (sample_rate as f64);

        for blk in 0..total_blocks {
            // Capture produces frames at `true_ratio * asio_frames` per render block, quantized to
            // `capture_period` packets just like WASAPI capture callbacks.
            cap_accum += (asio_frames as f64) * true_ratio;
            while cap_accum >= capture_period as f64 {
                cap_accum -= capture_period as f64;
                let samples = capture_period * channels;
                if let Ok(mut chunk) = producer.write_chunk_uninit(samples) {
                    let (first, second) = chunk.as_mut_slices();
                    let mut idx = 0usize;
                    for slice in [first, second] {
                        for slot in slice.iter_mut() {
                            let f_idx = cap_sample_idx + (idx / channels) as u64;
                            let ch = idx % channels;
                            let phase = 2.0 * std::f64::consts::PI * freq * (f_idx as f64)
                                / (sample_rate as f64);
                            let val = if ch == 0 {
                                phase.sin() as f32
                            } else {
                                phase.cos() as f32
                            };
                            slot.write(val);
                            idx += 1;
                        }
                    }
                    unsafe { chunk.commit_all() };
                    cap_sample_idx += capture_period as u64;
                } else {
                    producer_xruns += 1;
                }
            }

            let stats = comp.process(&mut consumer, |frame, ch, s| {
                out_block[frame * channels + ch] = s;
            });
            if stats.xrun {
                consumer_xruns += 1;
            }

            if blk >= check_start_block {
                ratio_sum += stats.ratio;
                fill_sum += (consumer.slots() / channels) as f64;
                eval_count += 1;
                let dev = (stats.ratio - true_ratio).abs();
                if dev > max_ratio_dev {
                    max_ratio_dev = dev;
                }
                for frame in 0..asio_frames {
                    let l = out_block[frame * channels];
                    if prev_l_valid {
                        let diff = (l - prev_l).abs() as f64;
                        if diff > max_step_err {
                            max_step_err = diff;
                        }
                    }
                    prev_l = l;
                    prev_l_valid = true;
                }
            }
        }

        // Excess above the theoretical max slope of the sine wave (catches clicks/glitches).
        let excess_step = (max_step_err - expected_max_step).max(0.0);
        let denom = eval_count.max(1) as f64;
        SimResult {
            comp,
            producer_xruns,
            consumer_xruns,
            mean_ratio: ratio_sum / denom,
            max_ratio_dev,
            mean_fill_frames: fill_sum / denom,
            excess_step,
        }
    }

    #[test]
    fn cubic_hermite_exact_on_constants_ramps_and_endpoints() {
        assert!((cubic_hermite(0.42, 0.42, 0.42, 0.42, 0.37) - 0.42).abs() < 1e-6);
        assert!((cubic_hermite(-1.0, 0.0, 1.0, 2.0, 0.25) - 0.25).abs() < 1e-6);
        assert_eq!(cubic_hermite(0.1, 0.75, -0.3, 0.9, 0.0), 0.75);
        assert!((cubic_hermite(0.1, 0.75, -0.3, 0.9, 1.0) - (-0.3)).abs() < 1e-6);
    }

    #[test]
    fn zero_drift_stays_locked_with_zero_xruns() {
        let res = run_drift_simulation(48_000, 128, 128, 0.0, 15.0, true);
        assert_eq!(res.producer_xruns, 0);
        assert_eq!(res.consumer_xruns, 0);
        assert!((res.mean_ratio - 1.0).abs() < 5e-5);
        assert!(
            (res.mean_fill_frames - res.comp.target_frames() as f64).abs() < 8.0,
            "mean fill {} drifted from target {}",
            res.mean_fill_frames,
            res.comp.target_frames()
        );
        assert!(res.excess_step < 0.01, "unexpected waveform glitch: {}", res.excess_step);
    }

    #[test]
    fn positive_clock_drift_converges_without_xruns() {
        // Capture running +1000 ppm (+0.1%) faster than render for 45 seconds
        // (would overflow by >2100 frames without drift compensation).
        let res = run_drift_simulation(48_000, 128, 128, 1000.0, 45.0, true);
        assert_eq!(res.producer_xruns, 0);
        assert_eq!(res.consumer_xruns, 0);
        assert!(
            (res.mean_ratio - 1.001).abs() < 5e-5,
            "expected mean ratio ~1.001, got {}",
            res.mean_ratio
        );
        // Pitch ripple stays < 500 ppm (< 0.9 cents, completely inaudible).
        assert!(
            res.max_ratio_dev < 5e-4,
            "excessive ratio ripple: {}",
            res.max_ratio_dev
        );
        assert!(
            (res.mean_fill_frames - res.comp.target_frames() as f64).abs() < 32.0,
            "mean fill {} drifted from target {}",
            res.mean_fill_frames,
            res.comp.target_frames()
        );
        assert!(res.excess_step < 0.01, "waveform glitch: {}", res.excess_step);
    }

    #[test]
    fn negative_clock_drift_converges_without_xruns() {
        // Capture running -1000 ppm (-0.1%) slower than render for 45 seconds
        // with mismatched capture/render packet sizes (480 vs 128 frames).
        let res = run_drift_simulation(48_000, 128, 480, -1000.0, 45.0, true);
        assert_eq!(res.producer_xruns, 0);
        assert_eq!(res.consumer_xruns, 0);
        assert!(
            (res.mean_ratio - 0.999).abs() < 5e-5,
            "expected mean ratio ~0.999, got {}",
            res.mean_ratio
        );
        assert!(
            res.max_ratio_dev < 5e-4,
            "excessive ratio ripple: {}",
            res.max_ratio_dev
        );
        assert!(
            (res.mean_fill_frames - res.comp.target_frames() as f64).abs() < 64.0,
            "mean fill {} drifted far from target {}",
            res.mean_fill_frames,
            res.comp.target_frames()
        );
        assert!(res.excess_step < 0.01, "waveform glitch: {}", res.excess_step);
    }

    #[test]
    fn bypass_mode_is_bit_exact_and_unity_ratio() {
        let channels = 2usize;
        let asio_frames = 64usize;
        let ring_frames = recommended_ring_frames(48_000, asio_frames, asio_frames);
        let (mut producer, mut consumer) = RingBuffer::<f32>::new(ring_frames * channels);
        let mut comp = CaptureDriftCompensator::new(
            channels,
            48_000,
            asio_frames,
            asio_frames,
            ring_frames,
            false,
        );

        let expected: Vec<f32> = (0..(asio_frames * channels))
            .map(|i| (i as f32) * 0.001 - 0.5)
            .collect();
        let mut chunk = producer.write_chunk_uninit(expected.len()).unwrap();
        let (a, b) = chunk.as_mut_slices();
        let mut idx = 0;
        for slice in [a, b] {
            for slot in slice.iter_mut() {
                slot.write(expected[idx]);
                idx += 1;
            }
        }
        unsafe { chunk.commit_all() };

        let mut actual = vec![0.0_f32; expected.len()];
        let stats = comp.process(&mut consumer, |frame, ch, s| {
            actual[frame * channels + ch] = s;
        });
        assert!(!stats.xrun);
        assert_eq!(stats.ratio, 1.0);
        assert_eq!(actual, expected);
    }

    #[test]
    fn underrun_and_overflow_recover_cleanly_without_panic() {
        let channels = 2usize;
        let asio_frames = 128usize;
        let ring_frames = recommended_ring_frames(48_000, asio_frames, asio_frames);
        let (mut producer, mut consumer) = RingBuffer::<f32>::new(ring_frames * channels);
        let mut comp = CaptureDriftCompensator::new(
            channels,
            48_000,
            asio_frames,
            asio_frames,
            ring_frames,
            true,
        );

        // Prime the ring to prime_threshold (target_frames + asio_frames + WINDOW_FRAMES).
        let prime_samples = (comp.target_frames() + asio_frames + WINDOW_FRAMES) * channels;
        let mut chunk = producer.write_chunk_uninit(prime_samples).unwrap();
        let (a, b) = chunk.as_mut_slices();
        for slice in [a, b] {
            for slot in slice.iter_mut() {
                slot.write(0.25);
            }
        }
        unsafe { chunk.commit_all() };

        // Drain without producing until underrun triggers.
        let mut saw_underrun = false;
        for _ in 0..10 {
            let stats = comp.process(&mut consumer, |_, _, _| {});
            if stats.xrun {
                saw_underrun = true;
                break;
            }
        }
        assert!(saw_underrun, "expected underrun when producer stopped");

        // Now overfill past max_safe_frames to verify overflow guard recovery.
        let flood_samples = (ring_frames - 16) * channels;
        let mut chunk = producer.write_chunk_uninit(flood_samples).unwrap();
        let (a, b) = chunk.as_mut_slices();
        for slice in [a, b] {
            for slot in slice.iter_mut() {
                slot.write(0.5);
            }
        }
        unsafe { chunk.commit_all() };

        // Re-prime trims backlog cleanly, then verify normal processing resumes without panic.
        let stats1 = comp.process(&mut consumer, |_, _, _| {});
        assert!(!stats1.xrun);
        assert!(
            (consumer.slots() / channels) <= comp.target_frames() + asio_frames,
            "backlog should be trimmed on re-prime"
        );

        // Flood again while ALREADY primed to hit the steady-state overflow guard.
        let remaining_cap = producer.slots().min((ring_frames - 32) * channels);
        let aligned = (remaining_cap / channels) * channels;
        let mut chunk = producer.write_chunk_uninit(aligned).unwrap();
        let (a, b) = chunk.as_mut_slices();
        for slice in [a, b] {
            for slot in slice.iter_mut() {
                slot.write(0.5);
            }
        }
        unsafe { chunk.commit_all() };

        let stats2 = comp.process(&mut consumer, |_, _, _| {});
        assert!(stats2.xrun, "expected overflow xrun when primed ring flooded");
        assert!(
            (consumer.slots() / channels) <= comp.target_frames() + asio_frames,
            "ring should snap back near target after overflow guard"
        );
    }
}
