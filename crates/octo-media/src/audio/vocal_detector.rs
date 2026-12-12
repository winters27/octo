use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use super::dsp;
use super::net_format;
use super::tool;

pub const VOCAL_PRESENT_MIN: f64 = 0.47;
pub const VOCAL_ABSENT_MAX: f64 = 0.45;
pub const VOCAL_GAIN_MIN: f64 = 0.08;
pub const VOCAL_STRONG_MIN: f64 = 0.56;
pub const VOCAL_DROP_MIN: f64 = 0.10;
pub const VOCAL_MOD_DROP_RATIO: f64 = 0.48;
pub const BASS_NORM_TOLERANCE_DB: f64 = 4.0;

const FRAME_SIZE: usize = 512;
const HOP_SIZE: usize = 256;
const AUTOCORR_FFT_SIZE: usize = 1024;
const MOD_FFT_SIZE: usize = 256;
const WINDOW_DURATION_S: f64 = 6.0;
const MAX_WINDOWS: usize = 4;
const MIN_TRACK_DURATION_S: f64 = 12.0;
const BODY_FOUR_WINDOWS_MIN_S: f64 = 36.0;
const MIN_LRC_TIMESTAMP_S: f64 = 3.0;
const MAX_VOCAL_STDOUT_BYTES: usize = 1024 * 1024;
const MONO_SIDE_RATIO: f64 = 0.05;
const SILENCE_RMS: f64 = 1e-4;
const VOICED_CORR_MIN: f64 = 0.45;
const LAG_MIN: usize = 38;
const LAG_MAX: usize = 188;
const LOW_BIN_LO: usize = 1;
const LOW_BIN_HI: usize = 8;
const VOC_BIN_LO: usize = 10;
const VOC_BIN_HI: usize = 109;
const HIGH_BIN_LO: usize = 112;
const HIGH_BIN_HI: usize = 240;
const AC_BP_LO: usize = 6;
const AC_BP_HI: usize = 218;
const MOD_TOTAL_LO: usize = 2;
const MOD_TOTAL_HI: usize = 82;
const MOD_SYL_LO: usize = 10;
const MOD_SYL_HI: usize = 33;
const EPS: f64 = 1e-12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WindowSource {
    Lrc,
    Body,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VocalWindow {
    pub start_s: f64,
    pub duration_s: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VocalProfile {
    pub score: f64,
    pub mod_3_8: f64,
    pub formant_flux: f64,
    pub mid_excess: f64,
    pub voiced_ratio: f64,
    pub bass_norm_db: f64,
    pub is_mono: bool,
    pub window_source: WindowSource,
}

#[derive(Debug, Clone, PartialEq)]
pub enum VocalVerdict {
    Present(VocalProfile),
    Absent(VocalProfile),
    Inconclusive(String),
}

impl VocalVerdict {
    pub fn profile(&self) -> Option<&VocalProfile> {
        match self {
            VocalVerdict::Present(profile) | VocalVerdict::Absent(profile) => Some(profile),
            VocalVerdict::Inconclusive(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VocalDropComparison {
    pub rejected: bool,
    pub old_score: f64,
    pub new_score: f64,
    pub mod_ratio: f64,
    pub bass_norm_db_diff: f64,
}

#[derive(Debug)]
pub struct VocalDetector {
    program: String,
    window_timeout: Duration,
    total_timeout: Duration,
    binary_missing: AtomicBool,
}

impl Default for VocalDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl VocalDetector {
    pub fn new() -> Self {
        Self::with_config("ffmpeg", Duration::from_secs(10), Duration::from_secs(15))
    }

    pub fn with_config(
        program: impl Into<String>,
        window_timeout: Duration,
        total_timeout: Duration,
    ) -> Self {
        Self {
            program: program.into(),
            window_timeout,
            total_timeout,
            binary_missing: AtomicBool::new(false),
        }
    }

    pub async fn analyze(&self, path: &Path, duration_s: f64, lrc_text: Option<&str>) -> VocalVerdict {
        if self.binary_missing.load(Ordering::Relaxed) {
            return VocalVerdict::Inconclusive(format!("{} is not available", self.program));
        }
        let Some((window_source, windows)) = select_windows(duration_s, lrc_text) else {
            return VocalVerdict::Inconclusive("track is too short for vocal analysis".into());
        };

        let deadline = tokio::time::Instant::now() + self.total_timeout;
        let permit = match tokio::time::timeout_at(deadline, tool::dsp_decode_semaphore().acquire()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => return VocalVerdict::Inconclusive("vocal decoder semaphore closed".into()),
            Err(_) => return VocalVerdict::Inconclusive("vocal analysis timed out".into()),
        };

        let mut decoded_windows: Vec<Vec<f32>> = Vec::with_capacity(windows.len());
        let path_text = path.to_string_lossy();
        for window in &windows {
            let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
                return VocalVerdict::Inconclusive("vocal analysis timed out".into());
            };
            if remaining.is_zero() {
                return VocalVerdict::Inconclusive("vocal analysis timed out".into());
            }
            let budget = self.window_timeout.min(remaining);
            let start_text = net_format::fixed(window.start_s, 0, 3);
            let duration_text = net_format::fixed(window.duration_s, 0, 3);
            let arguments = [
                "-nostdin",
                "-hide_banner",
                "-v",
                "error",
                "-ss",
                &start_text,
                "-t",
                &duration_text,
                "-i",
                &path_text,
                "-map",
                "0:a:0",
                "-ac",
                "2",
                "-ar",
                "16000",
                "-f",
                "f32le",
                "-acodec",
                "pcm_f32le",
                "-",
            ];
            let mut child = match tool::spawn(&self.program, &arguments) {
                Ok(child) => child,
                Err(error) => {
                    self.binary_missing.store(true, Ordering::Relaxed);
                    warn!("{} is not available for vocal analysis: {error}", self.program);
                    return VocalVerdict::Inconclusive(format!("{} is not available: {error}", self.program));
                }
            };
            let run = match tokio::time::timeout(
                budget,
                tool::collect_capped(&mut child, MAX_VOCAL_STDOUT_BYTES, tool::MAX_STDERR_BYTES),
            )
            .await
            {
                Ok(Ok(run)) => run,
                Ok(Err(error)) => {
                    tool::kill(&mut child).await;
                    warn!("vocal decode of {} failed: {error}", path.display());
                    return VocalVerdict::Inconclusive(format!("vocal decode failed: {error}"));
                }
                Err(_) => {
                    tool::kill(&mut child).await;
                    warn!("vocal decode of {} timed out", path.display());
                    return VocalVerdict::Inconclusive("vocal decode timed out".into());
                }
            };
            if run.exit_code != 0 || run.stdout.len() < 8 {
                debug!(
                    "vocal decode skipped window at {}s for {} (exit {}): {}",
                    start_text,
                    path.display(),
                    run.exit_code,
                    run.stderr.trim()
                );
                continue;
            }
            decoded_windows.push(dsp::decode_f32le(&run.stdout));
        }
        drop(permit);

        if decoded_windows.is_empty() {
            return VocalVerdict::Inconclusive("ffmpeg could not decode audio windows".into());
        }

        let profile = match tokio::task::spawn_blocking(move || {
            let refs: Vec<&[f32]> = decoded_windows.iter().map(Vec::as_slice).collect();
            analyze_stereo_pcm_windows(&refs, window_source)
        })
        .await
        {
            Ok(Some(profile)) => profile,
            Ok(None) => return VocalVerdict::Inconclusive("decoded audio had too little sound".into()),
            Err(error) => {
                warn!("vocal analysis task failed for {}: {error}", path.display());
                return VocalVerdict::Inconclusive(format!("vocal analysis task failed: {error}"));
            }
        };

        if profile.score >= VOCAL_PRESENT_MIN {
            VocalVerdict::Present(profile)
        } else {
            VocalVerdict::Absent(profile)
        }
    }
}

pub fn select_windows(duration_s: f64, lrc_text: Option<&str>) -> Option<(WindowSource, Vec<VocalWindow>)> {
    if !duration_s.is_finite() || duration_s < MIN_TRACK_DURATION_S {
        return None;
    }

    if let Some(lrc) = lrc_text {
        let lrc_windows = select_lrc_windows(lrc, duration_s);
        if !lrc_windows.is_empty() {
            return Some((WindowSource::Lrc, lrc_windows));
        }
    }

    let body_lo = 0.15 * duration_s;
    let body_hi = 0.85 * duration_s;
    let windows = if duration_s >= BODY_FOUR_WINDOWS_MIN_S {
        let max_start = body_hi - WINDOW_DURATION_S;
        [0.20, 0.40, 0.60, 0.80]
            .into_iter()
            .map(|fraction| {
                let start_s = (duration_s * fraction - WINDOW_DURATION_S * 0.5).clamp(body_lo, max_start);
                VocalWindow {
                    start_s,
                    duration_s: WINDOW_DURATION_S,
                }
            })
            .collect()
    } else {
        let span = body_hi - body_lo;
        let win_dur = (span * 0.5).min(WINDOW_DURATION_S);
        let slack = (span - 2.0 * win_dur).max(0.0);
        let first = body_lo + slack / 3.0;
        let second = body_hi - win_dur - slack / 3.0;
        vec![
            VocalWindow {
                start_s: first,
                duration_s: win_dur,
            },
            VocalWindow {
                start_s: second,
                duration_s: win_dur,
            },
        ]
    };
    Some((WindowSource::Body, windows))
}

fn select_lrc_windows(lrc_text: &str, duration_s: f64) -> Vec<VocalWindow> {
    let mut lines = parse_vocal_lrc_lines(lrc_text, duration_s);
    if lines.len() < 2 {
        return Vec::new();
    }
    lines.sort_by(|a, b| a.0.total_cmp(&b.0));

    let max_start = (duration_s - WINDOW_DURATION_S).max(0.0);
    let mut candidates: Vec<(f64, f64, usize, usize)> = Vec::with_capacity(lines.len());
    for &(ts, _) in &lines {
        let start = ts.clamp(0.0, max_start);
        let end = start + WINDOW_DURATION_S;
        let mut count = 0usize;
        let mut chars = 0usize;
        for &(other_ts, other_chars) in &lines {
            if other_ts >= start && other_ts <= end {
                count += 1;
                chars += other_chars;
            }
        }
        candidates.push((ts, start, count, chars));
    }

    let min_ts = lines[0].0;
    let max_ts = lines[lines.len() - 1].0;
    let span = (max_ts - min_ts).max(0.0);
    let mut selected: Vec<f64> = Vec::with_capacity(MAX_WINDOWS);

    let overlaps = |existing: &[f64], start: f64| -> bool {
        existing
            .iter()
            .any(|&other| (other - start).abs() < WINDOW_DURATION_S)
    };

    for bucket in 0..MAX_WINDOWS {
        let lo = min_ts + span * (bucket as f64 / MAX_WINDOWS as f64);
        let hi = min_ts + span * ((bucket + 1) as f64 / MAX_WINDOWS as f64);
        let mut best: Option<(usize, usize, f64)> = None;
        for &(ts, start, count, chars) in &candidates {
            let in_bucket = if bucket + 1 == MAX_WINDOWS {
                ts >= lo && ts <= hi
            } else {
                ts >= lo && ts < hi
            };
            if !in_bucket || overlaps(&selected, start) {
                continue;
            }
            if best.is_none_or(|(b_count, b_chars, _)| (count, chars) > (b_count, b_chars)) {
                best = Some((count, chars, start));
            }
        }
        if let Some((_, _, start)) = best {
            selected.push(start);
        }
    }

    while selected.len() < MAX_WINDOWS {
        let mut best: Option<(usize, usize, f64)> = None;
        for &(_, start, count, chars) in &candidates {
            if overlaps(&selected, start) {
                continue;
            }
            if best.is_none_or(|(b_count, b_chars, _)| (count, chars) > (b_count, b_chars)) {
                best = Some((count, chars, start));
            }
        }
        let Some((_, _, start)) = best else {
            break;
        };
        selected.push(start);
    }

    selected.sort_by(|a, b| a.total_cmp(b));
    selected
        .into_iter()
        .map(|start_s| VocalWindow {
            start_s,
            duration_s: WINDOW_DURATION_S,
        })
        .collect()
}

fn parse_vocal_lrc_lines(lrc_text: &str, duration_s: f64) -> Vec<(f64, usize)> {
    let mut out = Vec::new();
    for raw_line in lrc_text.lines() {
        let mut rest = raw_line.trim();
        let mut timestamps = Vec::new();
        while let Some(after_open) = rest.strip_prefix('[') {
            let Some(close_idx) = after_open.find(']') else {
                break;
            };
            let token = &after_open[..close_idx];
            let Some(ts) = parse_lrc_timestamp(token) else {
                break;
            };
            timestamps.push(ts);
            rest = after_open[close_idx + 1..].trim_start();
        }
        if timestamps.is_empty() {
            continue;
        }
        let cleaned = strip_inline_word_tags(rest);
        if !is_vocal_lyric_text(&cleaned) {
            continue;
        }
        let alnum = cleaned.chars().filter(|c| c.is_alphanumeric()).count();
        for ts in timestamps {
            if ts >= MIN_LRC_TIMESTAMP_S && ts < duration_s {
                out.push((ts, alnum));
            }
        }
    }
    out
}

fn parse_lrc_timestamp(token: &str) -> Option<f64> {
    let (min_part, rest) = token.split_once(':')?;
    if min_part.is_empty() || !min_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let minutes: f64 = min_part.parse().ok()?;
    let (sec_part, frac_part) = match rest.split_once('.').or_else(|| rest.split_once(':')) {
        Some((sec, frac)) => (sec, Some(frac)),
        None => (rest, None),
    };
    if sec_part.is_empty() || sec_part.len() > 2 || !sec_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seconds: f64 = sec_part.parse().ok()?;
    if seconds >= 60.0 {
        return None;
    }
    let fraction = match frac_part {
        None => 0.0,
        Some(frac) => {
            if frac.is_empty() || frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let raw: f64 = frac.parse().ok()?;
            let scale = match frac.len() {
                1 => 10.0,
                2 => 100.0,
                _ => 1000.0,
            };
            raw / scale
        }
    };
    let total = minutes * 60.0 + seconds + fraction;
    total.is_finite().then_some(total)
}

fn strip_inline_word_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        if let Some(close) = after.find('>') {
            let candidate = &after[..close];
            if parse_lrc_timestamp(candidate).is_some() {
                rest = &after[close + 1..];
                continue;
            }
        }
        out.push('<');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn is_vocal_lyric_text(raw: &str) -> bool {
    let text = raw.trim();
    if text.is_empty() {
        return false;
    }
    if text.chars().any(|c| matches!(c, '♪' | '♫' | '🎵' | '🎶')) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("[instrumental]")
        || lower.contains("(instrumental)")
        || lower.contains("(music)")
        || lower.contains("[music]")
    {
        return false;
    }
    let stripped = lower
        .trim_matches(|c: char| matches!(c, '[' | ']' | '(' | ')' | '{' | '}' | '-' | '*' | ' '))
        .trim();
    if matches!(
        stripped,
        "instrumental"
            | "music"
            | "interlude"
            | "intro"
            | "outro"
            | "solo"
            | "guitar solo"
            | "piano solo"
            | "instrumental break"
            | "music playing"
    ) {
        return false;
    }
    text.chars().filter(|c| c.is_alphanumeric()).count() >= 3
}

struct WindowMetrics {
    score: f64,
    mod_3_8: f64,
    formant_flux: f64,
    mid_excess: f64,
    voiced_ratio: f64,
    bass_norm_db: f64,
    is_mono: bool,
}

pub fn analyze_stereo_pcm_windows(windows: &[&[f32]], window_source: WindowSource) -> Option<VocalProfile> {
    let mut metrics: Vec<WindowMetrics> = windows.iter().filter_map(|w| analyze_window(w)).collect();
    if metrics.is_empty() {
        return None;
    }
    metrics.sort_by(|a, b| b.score.total_cmp(&a.score));
    let top_count = metrics.len().min(2);
    let top = &metrics[..top_count];
    let inv = 1.0 / top_count as f64;
    Some(VocalProfile {
        score: top.iter().map(|w| w.score).sum::<f64>() * inv,
        mod_3_8: top.iter().map(|w| w.mod_3_8).sum::<f64>() * inv,
        formant_flux: top.iter().map(|w| w.formant_flux).sum::<f64>() * inv,
        mid_excess: top.iter().map(|w| w.mid_excess).sum::<f64>() * inv,
        voiced_ratio: top.iter().map(|w| w.voiced_ratio).sum::<f64>() * inv,
        bass_norm_db: top.iter().map(|w| w.bass_norm_db).sum::<f64>() * inv,
        is_mono: top.iter().all(|w| w.is_mono),
        window_source,
    })
}

fn analyze_window(pcm: &[f32]) -> Option<WindowMetrics> {
    let n_samples = pcm.len() / 2;
    if n_samples < FRAME_SIZE {
        return None;
    }

    let mut mid = Vec::with_capacity(n_samples);
    let mut side = Vec::with_capacity(n_samples);
    let mut m_sq = 0.0f64;
    let mut s_sq = 0.0f64;
    for pair in pcm.as_chunks::<2>().0 {
        let l = f64::from(pair[0]);
        let r = f64::from(pair[1]);
        let m = 0.5 * (l + r);
        let s = 0.5 * (l - r);
        m_sq += m * m;
        s_sq += s * s;
        mid.push(m);
        side.push(s);
    }

    let m_rms = (m_sq / n_samples as f64).sqrt();
    if !m_rms.is_finite() || m_rms < SILENCE_RMS {
        return None;
    }
    let s_rms = (s_sq / n_samples as f64).sqrt();
    let is_mono = s_rms < MONO_SIDE_RATIO * m_rms;

    let num_frames = (n_samples - FRAME_SIZE) / HOP_SIZE + 1;
    if num_frames < 4 {
        return None;
    }

    let bh_window = dsp::blackman_harris(FRAME_SIZE);
    let mut re_m = vec![0.0f64; FRAME_SIZE];
    let mut im_m = vec![0.0f64; FRAME_SIZE];
    let mut re_s = vec![0.0f64; FRAME_SIZE];
    let mut im_s = vec![0.0f64; FRAME_SIZE];

    let voc_bins = VOC_BIN_HI - VOC_BIN_LO + 1;
    let mut e_voc_m_frames = Vec::with_capacity(num_frames);
    let mut voc_mags: Vec<Vec<f64>> = Vec::with_capacity(num_frames);
    let mut peakiness_frames = Vec::with_capacity(num_frames);

    let mut e_low_m_sum = 0.0f64;
    let mut e_low_s_sum = 0.0f64;
    let mut e_voc_m_sum = 0.0f64;
    let mut e_voc_s_sum = 0.0f64;
    let mut e_high_m_sum = 0.0f64;
    let mut e_high_s_sum = 0.0f64;
    let mut e_all_sum = 0.0f64;

    for frame_idx in 0..num_frames {
        let offset = frame_idx * HOP_SIZE;
        for i in 0..FRAME_SIZE {
            let w = bh_window[i];
            re_m[i] = mid[offset + i] * w;
            im_m[i] = 0.0;
            re_s[i] = side[offset + i] * w;
            im_s[i] = 0.0;
        }
        dsp::fft(&mut re_m, &mut im_m);
        dsp::fft(&mut re_s, &mut im_s);

        let mut e_voc_m_frame = 0.0f64;
        let mut log_sum = 0.0f64;
        let mut arith_sum = 0.0f64;
        let mut mag_sum = 0.0f64;
        let mut mags = Vec::with_capacity(voc_bins);

        for k in 1..=(FRAME_SIZE / 2) {
            let pm = re_m[k] * re_m[k] + im_m[k] * im_m[k];
            let ps = re_s[k] * re_s[k] + im_s[k] * im_s[k];
            e_all_sum += pm + ps;
            if (LOW_BIN_LO..=LOW_BIN_HI).contains(&k) {
                e_low_m_sum += pm;
                e_low_s_sum += ps;
            }
            if (VOC_BIN_LO..=VOC_BIN_HI).contains(&k) {
                e_voc_m_frame += pm;
                e_voc_m_sum += pm;
                e_voc_s_sum += ps;
                log_sum += (pm + 1e-18).ln();
                arith_sum += pm;
                let mag = pm.sqrt();
                mag_sum += mag;
                mags.push(mag);
            }
            if (HIGH_BIN_LO..=HIGH_BIN_HI).contains(&k) {
                e_high_m_sum += pm;
                e_high_s_sum += ps;
            }
        }

        let sfm = ((log_sum / voc_bins as f64).exp() / (arith_sum / voc_bins as f64 + 1e-18)).clamp(0.0, 1.0);
        let peakiness = (1.0 - sfm).powi(2);
        let norm = mag_sum + EPS;
        for mag in &mut mags {
            *mag /= norm;
        }
        e_voc_m_frames.push(e_voc_m_frame);
        voc_mags.push(mags);
        peakiness_frames.push(peakiness);
    }

    let bass_norm_db = 10.0 * ((e_low_m_sum + e_low_s_sum + EPS) / (e_all_sum + EPS)).log10();
    let max_e_voc_m = e_voc_m_frames.iter().copied().fold(0.0f64, f64::max);
    let active_thresh = (max_e_voc_m * 1e-3).max(1e-10);

    let env: Vec<f64> = e_voc_m_frames.iter().map(|&e| (e + EPS).ln()).collect();
    let mod_3_8 = compute_syllabic_modulation(&env);

    let mut flux_acc = 0.0f64;
    let mut flux_count = 0usize;
    for t in 2..num_frames {
        if e_voc_m_frames[t] >= active_thresh && e_voc_m_frames[t - 2] >= active_thresh {
            let tv: f64 = voc_mags[t]
                .iter()
                .zip(&voc_mags[t - 2])
                .map(|(&cur, &prev)| (cur - prev).max(0.0))
                .sum();
            flux_acc += peakiness_frames[t] * tv;
            flux_count += 1;
        }
    }
    let formant_flux = if flux_count == 0 {
        0.0
    } else {
        (flux_acc / flux_count as f64 * 1.8).clamp(0.0, 1.0)
    };

    let mid_excess = if is_mono {
        0.0
    } else {
        let voc_total = e_voc_m_sum + e_voc_s_sum;
        if voc_total < 1e-10 {
            0.0
        } else {
            let voc_mid_share = e_voc_m_sum / (voc_total + EPS);
            let low_total = e_low_m_sum + e_low_s_sum;
            let high_total = e_high_m_sum + e_high_s_sum;
            let nonvoc_mid_share = match (low_total > 1e-10, high_total > 1e-10) {
                (true, true) => 0.5 * (e_low_m_sum / (low_total + EPS) + e_high_m_sum / (high_total + EPS)),
                (true, false) => e_low_m_sum / (low_total + EPS),
                (false, true) => e_high_m_sum / (high_total + EPS),
                (false, false) => voc_mid_share,
            };
            (voc_mid_share - nonvoc_mid_share).clamp(0.0, 1.0)
        }
    };

    let mut ac_re = vec![0.0f64; AUTOCORR_FFT_SIZE];
    let mut ac_im = vec![0.0f64; AUTOCORR_FFT_SIZE];
    let mut active_count = 0usize;
    let mut voiced_count = 0usize;

    for (frame_idx, &frame_voc_energy) in e_voc_m_frames.iter().enumerate() {
        if frame_voc_energy < active_thresh {
            continue;
        }
        active_count += 1;
        let offset = frame_idx * HOP_SIZE;
        let slice = &mid[offset..offset + FRAME_SIZE];
        let mean = slice.iter().sum::<f64>() / FRAME_SIZE as f64;
        for (dst, &sample) in ac_re[..FRAME_SIZE].iter_mut().zip(slice) {
            *dst = sample - mean;
        }
        ac_re[FRAME_SIZE..].fill(0.0);
        ac_im.fill(0.0);
        dsp::fft(&mut ac_re, &mut ac_im);

        for k in 0..AC_BP_LO {
            ac_re[k] = 0.0;
            if k > 0 {
                ac_re[AUTOCORR_FFT_SIZE - k] = 0.0;
            }
        }
        for k in AC_BP_LO..=AC_BP_HI {
            let power = ac_re[k] * ac_re[k] + ac_im[k] * ac_im[k];
            ac_re[k] = power;
            ac_re[AUTOCORR_FFT_SIZE - k] = power;
        }
        for k in (AC_BP_HI + 1)..=(AUTOCORR_FFT_SIZE / 2) {
            ac_re[k] = 0.0;
            ac_re[AUTOCORR_FFT_SIZE - k] = 0.0;
        }
        ac_im.fill(0.0);
        dsp::fft(&mut ac_re, &mut ac_im);

        let r0 = ac_re[0];
        if r0 > EPS {
            let peak = (LAG_MIN..=LAG_MAX)
                .map(|lag| (ac_re[lag] / r0) * (FRAME_SIZE as f64 / (FRAME_SIZE - lag) as f64))
                .fold(0.0f64, f64::max);
            if peak >= VOICED_CORR_MIN {
                voiced_count += 1;
            }
        }
    }
    let voiced_ratio = if active_count == 0 {
        0.0
    } else {
        voiced_count as f64 / active_count as f64
    };

    let score = if is_mono {
        0.38 * mod_3_8 + 0.30 * formant_flux + 0.18 * voiced_ratio
    } else {
        0.34 * mod_3_8 + 0.28 * formant_flux + 0.20 * mid_excess + 0.18 * voiced_ratio
    }
    .clamp(0.0, 1.0);

    Some(WindowMetrics {
        score,
        mod_3_8,
        formant_flux,
        mid_excess,
        voiced_ratio,
        bass_norm_db,
        is_mono,
    })
}

fn compute_syllabic_modulation(env: &[f64]) -> f64 {
    if env.len() < 16 {
        return 0.0;
    }
    let count = env.len() as f64;
    let mean = env.iter().sum::<f64>() / count;
    let variance = env.iter().map(|&v| (v - mean) * (v - mean)).sum::<f64>() / count;
    let std_dev = variance.sqrt();
    if std_dev < 1e-6 {
        return 0.0;
    }
    let depth_scale = (std_dev / 0.20).min(1.0);

    let seg_len = env.len().min(MOD_FFT_SIZE);
    let mut starts = vec![0usize];
    if env.len() > MOD_FFT_SIZE {
        starts.push(env.len() - MOD_FFT_SIZE);
    }
    let seg_win = dsp::blackman_harris(seg_len);
    let mut power = vec![0.0f64; MOD_FFT_SIZE / 2 + 1];
    let mut re = vec![0.0f64; MOD_FFT_SIZE];
    let mut im = vec![0.0f64; MOD_FFT_SIZE];

    let x_mean = (seg_len - 1) as f64 * 0.5;
    let x_var: f64 = (0..seg_len)
        .map(|i| {
            let dx = i as f64 - x_mean;
            dx * dx
        })
        .sum();

    for start in starts {
        let seg = &env[start..start + seg_len];
        let y_mean = seg.iter().sum::<f64>() / seg_len as f64;
        let slope = if x_var > EPS {
            seg.iter()
                .enumerate()
                .map(|(i, &y)| (i as f64 - x_mean) * (y - y_mean))
                .sum::<f64>()
                / x_var
        } else {
            0.0
        };
        for i in 0..seg_len {
            let trend = y_mean + slope * (i as f64 - x_mean);
            re[i] = (seg[i] - trend) * seg_win[i];
        }
        re[seg_len..].fill(0.0);
        im.fill(0.0);
        dsp::fft(&mut re, &mut im);
        for (k, slot) in power.iter_mut().enumerate() {
            *slot += re[k] * re[k] + im[k] * im[k];
        }
    }

    let e_syl: f64 = power[MOD_SYL_LO..=MOD_SYL_HI].iter().sum();
    let e_tot: f64 = power[MOD_TOTAL_LO..=MOD_TOTAL_HI].iter().sum();
    if e_tot < 1e-9 {
        return 0.0;
    }
    ((e_syl / (e_tot + EPS)) * depth_scale).clamp(0.0, 1.0)
}

pub fn verify_vocals(old: Option<&VocalProfile>, new: &VocalProfile) -> bool {
    new.score >= VOCAL_PRESENT_MIN
        && (old.is_none_or(|o| new.score - o.score >= VOCAL_GAIN_MIN) || new.score >= VOCAL_STRONG_MIN)
}

pub fn detect_vocal_drop(old: &VocalProfile, new: &VocalProfile) -> VocalDropComparison {
    let mod_ratio = new.mod_3_8 / old.mod_3_8.max(1e-6);
    let bass_norm_db_diff = (new.bass_norm_db - old.bass_norm_db).abs();
    let rejected = old.score >= VOCAL_PRESENT_MIN
        && new.score < VOCAL_PRESENT_MIN
        && ((new.score < VOCAL_ABSENT_MAX && old.score - new.score >= VOCAL_DROP_MIN)
            || (mod_ratio < VOCAL_MOD_DROP_RATIO && bass_norm_db_diff <= BASS_NORM_TOLERANCE_DB));
    VocalDropComparison {
        rejected,
        old_score: old.score,
        new_score: new.score,
        mod_ratio,
        bass_norm_db_diff,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_SAMPLE_RATE: f64 = 16_000.0;

    fn formant_gain(freq: f64, center: f64, bandwidth: f64) -> f64 {
        let delta = (freq - center) / bandwidth;
        1.0 / (1.0 + delta * delta)
    }

    fn make_vocal_pcm(duration_s: f64, mono: bool) -> Vec<f32> {
        let frames = (duration_s * TEST_SAMPLE_RATE) as usize;
        let mut pcm = Vec::with_capacity(frames * 2);
        let mut phase = 0.0f64;
        for i in 0..frames {
            let t = i as f64 / TEST_SAMPLE_RATE;
            let f0 = 185.0 + 25.0 * (2.0 * std::f64::consts::PI * 1.3 * t).sin();
            phase += 2.0 * std::f64::consts::PI * f0 / TEST_SAMPLE_RATE;
            let syl = 0.08 + 0.92 * (0.5 + 0.5 * (2.0 * std::f64::consts::PI * 3.6 * t).sin()).powi(2);
            let vowel = 0.5 + 0.5 * (2.0 * std::f64::consts::PI * 2.1 * t).sin();
            let f1 = 350.0 + 400.0 * vowel;
            let f2 = 1050.0 + 1150.0 * (1.0 - vowel);
            let f3 = 2500.0 + 350.0 * vowel;

            let mut voice_raw = 0.0f64;
            for h in 1..=14 {
                let hf = f0 * h as f64;
                let gain = 1.0 * formant_gain(hf, f1, 90.0)
                    + 0.75 * formant_gain(hf, f2, 140.0)
                    + 0.45 * formant_gain(hf, f3, 200.0);
                voice_raw += gain * (phase * h as f64).sin();
            }
            let voice = 0.30 * syl * voice_raw;

            let bass = 0.20 * (2.0 * std::f64::consts::PI * 75.0 * t).sin()
                + 0.08 * (2.0 * std::f64::consts::PI * 150.0 * t).sin();
            let pad_l = 0.12
                * ((2.0 * std::f64::consts::PI * 330.0 * t).sin()
                    + 0.6 * (2.0 * std::f64::consts::PI * 495.0 * t).sin()
                    + 0.5 * (2.0 * std::f64::consts::PI * 4200.0 * t).sin());
            let pad_r = 0.12
                * ((2.0 * std::f64::consts::PI * 330.0 * t).cos()
                    + 0.6 * (2.0 * std::f64::consts::PI * 554.0 * t).sin()
                    + 0.5 * (2.0 * std::f64::consts::PI * 5100.0 * t).sin());

            if mono {
                let m = (bass + 0.5 * (pad_l + pad_r) + voice) as f32;
                pcm.push(m);
                pcm.push(m);
            } else {
                pcm.push((bass + pad_l + voice) as f32);
                pcm.push((bass + pad_r + voice) as f32);
            }
        }
        pcm
    }

    fn make_instrumental_pcm(duration_s: f64) -> Vec<f32> {
        let frames = (duration_s * TEST_SAMPLE_RATE) as usize;
        let mut pcm = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f64 / TEST_SAMPLE_RATE;
            let kick_env = 0.8 + 0.2 * (2.0 * std::f64::consts::PI * 1.5 * t).sin();
            let bass = kick_env
                * (0.20 * (2.0 * std::f64::consts::PI * 75.0 * t).sin()
                    + 0.08 * (2.0 * std::f64::consts::PI * 150.0 * t).sin());
            let pad_l = 0.12
                * ((2.0 * std::f64::consts::PI * 330.0 * t).sin()
                    + 0.6 * (2.0 * std::f64::consts::PI * 495.0 * t).sin()
                    + 0.5 * (2.0 * std::f64::consts::PI * 4200.0 * t).sin());
            let pad_r = 0.12
                * ((2.0 * std::f64::consts::PI * 330.0 * t).cos()
                    + 0.6 * (2.0 * std::f64::consts::PI * 554.0 * t).sin()
                    + 0.5 * (2.0 * std::f64::consts::PI * 5100.0 * t).sin());
            pcm.push((bass + pad_l) as f32);
            pcm.push((bass + pad_r) as f32);
        }
        pcm
    }

    #[test]
    fn select_windows_uses_dense_lrc_clusters() {
        let lrc = "\
[ti:Test Song]
[00:01.20] Early adlib should be ignored
[00:05.00] [Instrumental]
[00:09.00] ♪ ♪ ♪
[00:13.00] (Music)
[00:17.00] Oh
[00:22.00] First verse opening line right here
[00:24.50] First verse second line keeps going
[00:27.00] First verse third line strong vocals
[01:02.00] Second verse opening line right here
[01:04.50] Second verse second line keeps going
[01:07.00] Second verse third line strong vocals
[01:45.00] Third verse opening line right here
[01:47.50] Third verse second line keeps going
[01:50.00] Third verse third line strong vocals
[02:35.00] Fourth verse opening line right here
[02:37.50] Fourth verse second line keeps going
[02:40.00] Fourth verse third line strong vocals
";
        let (source, windows) = select_windows(210.0, Some(lrc)).expect("windows selected");
        assert_eq!(source, WindowSource::Lrc);
        assert_eq!(windows.len(), 4);
        for w in &windows {
            assert!(w.start_s >= 20.0, "window landed in intro: {w:?}");
            assert!(w.start_s + w.duration_s <= 210.0, "window exceeded track: {w:?}");
            assert_eq!(w.duration_s, 6.0);
        }
        for pair in windows.windows(2) {
            assert!(pair[0].start_s + pair[0].duration_s <= pair[1].start_s);
        }
        assert!((windows[0].start_s - 22.0).abs() < 6.0);
        assert!((windows[1].start_s - 62.0).abs() < 6.0);
        assert!((windows[2].start_s - 105.0).abs() < 6.0);
        assert!((windows[3].start_s - 155.0).abs() < 6.0);
    }

    #[test]
    fn fallback_windows_stay_inside_body() {
        assert!(select_windows(8.0, None).is_none());
        assert!(select_windows(11.9, None).is_none());

        let (src_short, short_windows) = select_windows(28.0, None).expect("28s track");
        assert_eq!(src_short, WindowSource::Body);
        assert_eq!(short_windows.len(), 2);
        for w in &short_windows {
            assert!(w.start_s >= 28.0 * 0.15 - 1e-9, "{w:?}");
            assert!(w.start_s + w.duration_s <= 28.0 * 0.85 + 1e-9, "{w:?}");
        }
        assert!(short_windows[0].start_s + short_windows[0].duration_s <= short_windows[1].start_s + 1e-9);

        let (src_long, long_windows) = select_windows(240.0, None).expect("240s track");
        assert_eq!(src_long, WindowSource::Body);
        assert_eq!(long_windows.len(), 4);
        for w in &long_windows {
            assert_eq!(w.duration_s, 6.0);
            assert!(w.start_s >= 240.0 * 0.15 - 1e-9, "{w:?}");
            assert!(w.start_s + w.duration_s <= 240.0 * 0.85 + 1e-9, "{w:?}");
        }
        for pair in long_windows.windows(2) {
            assert!(pair[0].start_s + pair[0].duration_s <= pair[1].start_s + 1e-9);
        }

        let (_, boundary_windows) = select_windows(36.0, None).expect("36s boundary");
        assert_eq!(boundary_windows.len(), 4);
        for pair in boundary_windows.windows(2) {
            assert!(pair[0].start_s + pair[0].duration_s <= pair[1].start_s + 1e-9);
        }
    }

    #[test]
    fn accepts_vocal_rejects_instrumental_fixture() {
        let vocal_stereo = make_vocal_pcm(6.0, false);
        let vocal_mono = make_vocal_pcm(6.0, true);
        let instrumental = make_instrumental_pcm(6.0);

        let stereo_profile = analyze_stereo_pcm_windows(
            &[vocal_stereo.as_slice(), vocal_stereo.as_slice()],
            WindowSource::Body,
        )
        .expect("stereo vocal profile");
        let mono_profile = analyze_stereo_pcm_windows(
            &[vocal_mono.as_slice(), vocal_mono.as_slice()],
            WindowSource::Body,
        )
        .expect("mono vocal profile");
        let inst_profile = analyze_stereo_pcm_windows(
            &[instrumental.as_slice(), instrumental.as_slice()],
            WindowSource::Body,
        )
        .expect("instrumental profile");

        assert!(!stereo_profile.is_mono, "{stereo_profile:?}");
        assert!(mono_profile.is_mono, "{mono_profile:?}");
        assert!(
            stereo_profile.score >= VOCAL_PRESENT_MIN,
            "stereo vocal too low: {stereo_profile:?}"
        );
        assert!(
            mono_profile.score >= VOCAL_PRESENT_MIN,
            "mono vocal too low: {mono_profile:?}"
        );
        assert!(
            inst_profile.score <= VOCAL_ABSENT_MAX,
            "instrumental too high: {inst_profile:?}"
        );

        assert!(verify_vocals(Some(&inst_profile), &stereo_profile));
        assert!(verify_vocals(Some(&inst_profile), &mono_profile));
        assert!(verify_vocals(None, &stereo_profile));
        assert!(!verify_vocals(Some(&stereo_profile), &inst_profile));
        assert!(!verify_vocals(None, &inst_profile));

        let drop = detect_vocal_drop(&stereo_profile, &inst_profile);
        assert!(drop.rejected, "expected vocal drop rejection: {drop:?}");
        assert!(drop.old_score - drop.new_score >= VOCAL_DROP_MIN, "{drop:?}");
        assert!(drop.bass_norm_db_diff <= BASS_NORM_TOLERANCE_DB, "{drop:?}");

        let mod_drop_candidate = VocalProfile {
            score: VOCAL_ABSENT_MAX + 0.01,
            mod_3_8: stereo_profile.mod_3_8 * 0.35,
            bass_norm_db: stereo_profile.bass_norm_db + 1.0,
            ..stereo_profile.clone()
        };
        let mod_drop = detect_vocal_drop(&stereo_profile, &mod_drop_candidate);
        assert!(
            mod_drop.rejected,
            "expected mod_ratio branch rejection: {mod_drop:?}"
        );
        assert!(mod_drop.mod_ratio < VOCAL_MOD_DROP_RATIO, "{mod_drop:?}");

        let keep = detect_vocal_drop(&stereo_profile, &stereo_profile);
        assert!(!keep.rejected, "same vocal must not reject: {keep:?}");
    }

    #[tokio::test]
    async fn missing_or_hanging_ffmpeg_bounded_cleanup() {
        let dir = tempfile::tempdir().expect("temp dir");
        let dummy = dir.path().join("sample.flac");

        let missing = VocalDetector::with_config(
            "octo-nonexistent-ffmpeg-binary-test",
            Duration::from_millis(200),
            Duration::from_millis(400),
        );
        let missing_verdict = missing.analyze(&dummy, 180.0, None).await;
        assert!(
            matches!(missing_verdict, VocalVerdict::Inconclusive(_)),
            "{missing_verdict:?}"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let script = dir.path().join("hang-ffmpeg.sh");
            std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").expect("write stub");
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");

            let hanging = VocalDetector::with_config(
                script.to_string_lossy(),
                Duration::from_millis(200),
                Duration::from_millis(400),
            );
            let started = std::time::Instant::now();
            let verdict = hanging.analyze(&dummy, 180.0, None).await;
            let elapsed = started.elapsed();
            assert!(
                matches!(verdict, VocalVerdict::Inconclusive(_)),
                "expected inconclusive on timeout: {verdict:?}"
            );
            assert!(
                elapsed < Duration::from_secs(1),
                "timeout cleanup took too long: {elapsed:?}"
            );
        }
    }
}
