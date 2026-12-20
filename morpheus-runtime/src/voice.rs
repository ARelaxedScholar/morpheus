//! Codebase-aware voice capture, STT adapter, and deterministic code-snapping.
//!
//! Designed strictly under the Lightspeed Doctrine:
//! - Zero audio init, zero threads, and zero RSS cost until triggered.
//! - Zero C audio library bindings or bundled ML weights in the default binary.
//! - Audio capture uses OS-native PCM pipes (`pw-record`, `parec`, `arecord`,
//!   `rec`, or `ffmpeg`) with stderr suppressed so TUI output is never corrupted.
//! - Live audio metrics (RMS + 3 frequency bands) are published via a single
//!   lock-free `AtomicU64` so the 60 fps 4D Pentachoron never blocks.
//! - Free-first STT: one OpenAI-compatible HTTP multipart adapter over existing
//!   `ureq` supports local `whisper-server` ($0 offline), Groq free tier
//!   (`whisper-large-v3-turbo`), and OpenAI BYOK (`gpt-4o-transcribe`).

use crate::error::{Result, RuntimeError};
use crate::secrets::SecretStore;
use crate::stash::{StashAction, StashTargetMode};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Standard PCM sample rate expected by Whisper/Groq/OpenAI/Deepgram.
pub const VOICE_SAMPLE_RATE: u32 = 16_000;
/// Cap in-memory capture at 5 minutes of 16 kHz mono s16le (~9.6 MB).
pub const MAX_CAPTURE_PCM_BYTES: usize = 16_000 * 2 * 300;
/// Maximum files indexed per repo for deterministic path snapping.
const MAX_INDEXED_FILES: usize = 500;
/// Maximum terms in the Hot Repo Lexicon.
const MAX_LEXICON_TERMS: usize = 150;

/// Lock-free audio envelope snapshot consumed by the 60 fps Pentachoron.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VoiceDeform {
    /// Smoothed RMS amplitude in `0.0..=1.0`.
    pub rms: f64,
    /// Low-frequency energy in `0.0..=1.0` (radial breathing).
    pub low: f64,
    /// Mid-frequency energy in `0.0..=1.0` (4D rotation boost).
    pub mid: f64,
    /// High-frequency energy in `0.0..=1.0` (4D W-axis shimmer).
    pub high: f64,
    /// False while the OS capture pipe is still warming up; true once PCM flows.
    pub mic_ready: bool,
}

/// Lock-free atomic bridge between the audio capture thread and the TUI thread.
#[derive(Debug, Default)]
pub struct AtomicVoiceMetrics {
    /// Packed as 4 x u16 (rms, low, mid, high) scaled to `0..=65535`.
    packed: AtomicU64,
    mic_ready: AtomicBool,
}

impl AtomicVoiceMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn store(&self, rms: f32, low: f32, mid: f32, high: f32) {
        let q = |v: f32| -> u64 { (v.clamp(0.0, 1.0) * 65535.0).round() as u64 };
        let packed = q(rms) | (q(low) << 16) | (q(mid) << 32) | (q(high) << 48);
        self.packed.store(packed, Ordering::Relaxed);
        self.mic_ready.store(true, Ordering::Release);
    }

    pub fn snapshot(&self) -> VoiceDeform {
        let ready = self.mic_ready.load(Ordering::Acquire);
        let packed = self.packed.load(Ordering::Relaxed);
        let u = |shift: u32| -> f64 { ((packed >> shift) & 0xffff) as f64 / 65535.0 };
        VoiceDeform {
            rms: u(0),
            low: u(16),
            mid: u(32),
            high: u(48),
            mic_ready: ready,
        }
    }
}

/// Active OS-pipe PCM audio capture session.
pub struct AudioCapture {
    stop_flag: Arc<AtomicBool>,
    child_pid: Arc<AtomicU32>,
    committed_bytes: Arc<AtomicUsize>,
    metrics: Arc<AtomicVoiceMetrics>,
    backend_name: &'static str,
    started_at: Instant,
    worker: Option<JoinHandle<Vec<u8>>>,
}

impl AudioCapture {
    /// Start capturing 16 kHz mono s16le PCM using the first available OS tool.
    pub fn start() -> Result<Self> {
        Self::start_with_segments(None)
    }

    /// Start capturing 16 kHz mono s16le PCM while emitting completed speech
    /// segments at natural pauses so STT can transcribe live as the user speaks.
    pub fn start_streaming(segment_tx: mpsc::Sender<Vec<u8>>) -> Result<Self> {
        Self::start_with_segments(Some(segment_tx))
    }

    fn start_with_segments(segment_tx: Option<mpsc::Sender<Vec<u8>>>) -> Result<Self> {
        let (child, backend_name) = spawn_capture_process()?;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let child_pid = Arc::new(AtomicU32::new(child.id()));
        let committed_bytes = Arc::new(AtomicUsize::new(0));
        let metrics = Arc::new(AtomicVoiceMetrics::new());

        let stop_clone = Arc::clone(&stop_flag);
        let pid_clone = Arc::clone(&child_pid);
        let committed_clone = Arc::clone(&committed_bytes);
        let metrics_clone = Arc::clone(&metrics);
        let worker = thread::Builder::new()
            .name("morpheus-voice-cap".into())
            .spawn(move || {
                capture_loop(
                    child,
                    stop_clone,
                    pid_clone,
                    committed_clone,
                    metrics_clone,
                    segment_tx,
                )
            })
            .map_err(|e| RuntimeError::Adapter(format!("spawn voice capture thread: {e}")))?;

        Ok(Self {
            stop_flag,
            child_pid,
            committed_bytes,
            metrics,
            backend_name,
            started_at: Instant::now(),
            worker: Some(worker),
        })
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend_name
    }

    pub fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    pub fn metrics(&self) -> Arc<AtomicVoiceMetrics> {
        Arc::clone(&self.metrics)
    }

    pub fn snapshot(&self) -> VoiceDeform {
        self.metrics.snapshot()
    }

    /// Stop capture, reap the OS audio process, and return raw PCM s16le bytes.
    pub fn stop_pcm(mut self) -> Vec<u8> {
        stop_and_reap_capture(&self.stop_flag, &self.child_pid, &mut self.worker)
    }

    /// Stop capture and return a valid, gain-normalized 16 kHz mono WAV buffer.
    pub fn stop_wav(self) -> Vec<u8> {
        let mut pcm = self.stop_pcm();
        normalize_pcm_s16le(&mut pcm);
        pcm_s16le_to_wav(&pcm, VOICE_SAMPLE_RATE, 1)
    }

    /// Stop streaming capture and return `(tail_wav, total_duration_secs, total_peak_dbfs)`,
    /// where `tail_wav` contains only the uncommitted audio after the last live
    /// segment emitted to `segment_tx`.
    pub fn stop_tail_wav(mut self) -> (Vec<u8>, f32, f32) {
        let pcm = stop_and_reap_capture(&self.stop_flag, &self.child_pid, &mut self.worker);
        let (total_dur, peak_db) = pcm_stats(&pcm);
        let committed = self.committed_bytes.load(Ordering::Acquire).min(pcm.len()) & !1;
        let mut tail = pcm[committed..].to_vec();
        normalize_pcm_s16le(&mut tail);
        (
            pcm_s16le_to_wav(&tail, VOICE_SAMPLE_RATE, 1),
            total_dur,
            peak_db,
        )
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        let _ = stop_and_reap_capture(&self.stop_flag, &self.child_pid, &mut self.worker);
    }
}

const CAPTURE_SIGINT_GRACE_MS: u64 = 300;
const CAPTURE_SIGKILL_WAIT_MS: u64 = 1_200;

fn stop_and_reap_capture(
    stop_flag: &AtomicBool,
    child_pid: &AtomicU32,
    worker: &mut Option<thread::JoinHandle<Vec<u8>>>,
) -> Vec<u8> {
    stop_flag.store(true, Ordering::Release);
    signal_capture_stop(child_pid);
    let Some(handle) = worker.take() else {
        return Vec::new();
    };
    let grace_deadline = Instant::now() + Duration::from_millis(CAPTURE_SIGINT_GRACE_MS);
    while !handle.is_finished() && Instant::now() < grace_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    if !handle.is_finished() {
        signal_capture_kill(child_pid);
        let kill_deadline = Instant::now() + Duration::from_millis(CAPTURE_SIGKILL_WAIT_MS);
        while !handle.is_finished() && Instant::now() < kill_deadline {
            thread::sleep(Duration::from_millis(10));
        }
    }
    if handle.is_finished() {
        handle.join().unwrap_or_default()
    } else {
        // Last-resort safeguard: never block the caller indefinitely even if a
        // kernel/driver read is wedged; process group already received SIGKILL.
        Vec::new()
    }
}

fn signal_capture_stop(child_pid: &AtomicU32) {
    let pid = child_pid.load(Ordering::Acquire);
    if pid == 0 {
        return;
    }
    #[cfg(unix)]
    if let Ok(raw_pid) = i32::try_from(pid) {
        // SAFETY: The capture child is spawned in its own process group
        // (`setpgid(0, 0)`), so signaling `-raw_pid` delivers SIGINT to the
        // shell and any capture grandchild cleanly. `capture_loop` zeroes
        // `child_pid` before `wait()`.
        unsafe {
            if libc::kill(-raw_pid, libc::SIGINT) != 0 {
                libc::kill(raw_pid, libc::SIGINT);
            }
        }
    }
}

fn signal_capture_kill(child_pid: &AtomicU32) {
    let pid = child_pid.load(Ordering::Acquire);
    if pid == 0 {
        return;
    }
    #[cfg(unix)]
    if let Ok(raw_pid) = i32::try_from(pid) {
        // SAFETY: Escalates to SIGKILL for the capture child's dedicated
        // process group when SIGINT was trapped or ignored, closing stdout
        // promptly so `capture_loop` unblocks and reaps the child.
        unsafe {
            if libc::kill(-raw_pid, libc::SIGKILL) != 0 {
                libc::kill(raw_pid, libc::SIGKILL);
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn capture_candidates() -> &'static [(&'static str, &'static [&'static str], &'static str)] {
    &[
        (
            "rec",
            &[
                "-q",
                "-t",
                "raw",
                "-b",
                "16",
                "-e",
                "signed-integer",
                "-L",
                "-c",
                "1",
                "-r",
                "16000",
                "-",
            ],
            "sox-rec",
        ),
        (
            "ffmpeg",
            &[
                "-nostdin",
                "-loglevel",
                "quiet",
                "-f",
                "avfoundation",
                "-i",
                ":default",
                "-ar",
                "16000",
                "-ac",
                "1",
                "-f",
                "s16le",
                "-",
            ],
            "ffmpeg",
        ),
    ]
}

#[cfg(not(target_os = "macos"))]
fn pulse_socket_available() -> bool {
    if std::env::var_os("PULSE_SERVER").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    if let Some(xdg_runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        if PathBuf::from(xdg_runtime).join("pulse/native").exists() {
            return true;
        }
    }
    false
}

#[cfg(not(target_os = "macos"))]
fn capture_candidates_for(
    pulse_available: bool,
) -> &'static [(&'static str, &'static [&'static str], &'static str)] {
    const PULSE_FIRST: &[(&str, &[&str], &str)] = &[
        (
            "parec",
            &[
                "--format=s16le",
                "--rate=16000",
                "--channels=1",
                "--raw",
                "--latency-msec=20",
            ],
            "pulseaudio",
        ),
        (
            "pw-record",
            &[
                "--raw",
                "--latency",
                "20ms",
                "--format",
                "s16",
                "--rate",
                "16000",
                "--channels",
                "1",
                "-",
            ],
            "pipewire",
        ),
        (
            "arecord",
            &[
                "-q", "-f", "S16_LE", "-r", "16000", "-c", "1", "-t", "raw", "-",
            ],
            "alsa",
        ),
        (
            "rec",
            &[
                "-q",
                "-t",
                "raw",
                "-b",
                "16",
                "-e",
                "signed-integer",
                "-L",
                "-c",
                "1",
                "-r",
                "16000",
                "-",
            ],
            "sox-rec",
        ),
    ];
    const PIPEWIRE_FIRST: &[(&str, &[&str], &str)] = &[
        (
            "pw-record",
            &[
                "--raw",
                "--latency",
                "20ms",
                "--format",
                "s16",
                "--rate",
                "16000",
                "--channels",
                "1",
                "-",
            ],
            "pipewire",
        ),
        (
            "parec",
            &[
                "--format=s16le",
                "--rate=16000",
                "--channels=1",
                "--raw",
                "--latency-msec=20",
            ],
            "pulseaudio",
        ),
        (
            "arecord",
            &[
                "-q", "-f", "S16_LE", "-r", "16000", "-c", "1", "-t", "raw", "-",
            ],
            "alsa",
        ),
        (
            "rec",
            &[
                "-q",
                "-t",
                "raw",
                "-b",
                "16",
                "-e",
                "signed-integer",
                "-L",
                "-c",
                "1",
                "-r",
                "16000",
                "-",
            ],
            "sox-rec",
        ),
    ];
    if pulse_available {
        PULSE_FIRST
    } else {
        PIPEWIRE_FIRST
    }
}

#[cfg(not(target_os = "macos"))]
fn capture_candidates() -> &'static [(&'static str, &'static [&'static str], &'static str)] {
    capture_candidates_for(pulse_socket_available())
}

fn configure_capture_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setpgid(0, 0)` is async-signal-safe and isolates the capture
        // process (and any shell grandchildren) into its own process group so
        // SIGINT/SIGKILL on stop never leaves orphaned children holding stdout.
        unsafe {
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
    }
}

fn spawn_capture_process() -> Result<(Child, &'static str)> {
    if let Some(custom) = std::env::var_os("MORPHEUS_VOICE_RECORD_CMD").filter(|v| !v.is_empty()) {
        let cmd_str = custom.to_string_lossy().into_owned();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &cmd_str])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        configure_capture_process_group(&mut cmd);
        let child = cmd.spawn().map_err(|e| {
            RuntimeError::Adapter(format!("failed to start MORPHEUS_VOICE_RECORD_CMD: {e}"))
        })?;
        return Ok((child, "custom"));
    }

    for &(bin, args, label) in capture_candidates() {
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        configure_capture_process_group(&mut cmd);
        if let Ok(child) = cmd.spawn() {
            return Ok((child, label));
        }
    }

    Err(RuntimeError::Adapter(
        "no audio capture tool found (install pipewire/pw-record, pulseaudio/parec, alsa/arecord, or sox, or set MORPHEUS_VOICE_RECORD_CMD)".into(),
    ))
}

fn capture_loop(
    mut child: Child,
    stop: Arc<AtomicBool>,
    child_pid: Arc<AtomicU32>,
    committed_bytes: Arc<AtomicUsize>,
    metrics: Arc<AtomicVoiceMetrics>,
    segment_tx: Option<mpsc::Sender<Vec<u8>>>,
) -> Vec<u8> {
    let mut pcm = Vec::with_capacity(16_000 * 2 * 10);
    let Some(mut stdout) = child.stdout.take() else {
        child_pid.store(0, Ordering::Release);
        let _ = child.kill();
        let _ = child.wait();
        return pcm;
    };

    // 20 ms frame at 16 kHz mono s16le = 320 samples = 640 bytes.
    let mut chunk = [0u8; 640];
    let mut aligned = [0u8; 642];
    let mut carry: Option<u8> = None;
    let mut lp_state = 0.0f32;
    let mut prev_sample = 0.0f32;
    let mut noise_floor = 0.0025f32;
    let mut floor_initialized = false;
    let mut smooth_rms = 0.0f32;
    let mut smooth_low = 0.0f32;
    let mut smooth_mid = 0.0f32;
    let mut smooth_high = 0.0f32;
    let mut post_stop_bytes = 0usize;
    let mut saw_eof = false;
    let mut seg_start = 0usize;
    let mut saw_speech_in_seg = false;
    let mut silence_frames = 0usize;

    loop {
        match stdout.read(&mut chunk) {
            Ok(0) => {
                saw_eof = true;
                break;
            }
            Ok(n) => {
                let remaining = MAX_CAPTURE_PCM_BYTES.saturating_sub(pcm.len());
                if remaining > 0 {
                    pcm.extend_from_slice(&chunk[..n.min(remaining)]);
                }
                if stop.load(Ordering::Acquire) {
                    post_stop_bytes = post_stop_bytes.saturating_add(n);
                    // Allow bounded drain of any flushed tail (e.g. pw-record's 4 KiB
                    // stdio buffer on SIGINT), then force-exit if a child ignores SIGINT.
                    if post_stop_bytes >= 16_384 {
                        break;
                    }
                    continue;
                }
                let mut offset = 0usize;
                if let Some(prev) = carry.take() {
                    aligned[0] = prev;
                    offset = 1;
                }
                aligned[offset..offset + n].copy_from_slice(&chunk[..n]);
                let total = offset + n;
                let even = total & !1;
                if total % 2 == 1 {
                    carry = Some(aligned[even]);
                }
                if even > 0 {
                    let (raw_rms, raw_low, raw_high) =
                        raw_pcm_band_rms(&aligned[..even], &mut lp_state, &mut prev_sample);
                    if !floor_initialized && raw_rms > 0.0 {
                        noise_floor = raw_rms.clamp(0.0005, 0.012);
                        floor_initialized = true;
                    } else if raw_rms < noise_floor {
                        noise_floor = (noise_floor * 0.90 + raw_rms * 0.10).max(0.0004);
                    } else if raw_rms < noise_floor * 2.5 {
                        noise_floor = (noise_floor * 0.992 + raw_rms * 0.008).min(0.025);
                    }
                    let gate = noise_floor * 1.35;
                    let shape = |raw: f32, floor_scale: f32, gain: f32| -> f32 {
                        let excess = (raw - gate * floor_scale).max(0.0);
                        (excess * gain).min(1.0).powf(0.55)
                    };
                    let rms = shape(raw_rms, 1.0, 16.0);
                    let low = shape(raw_low, 0.85, 19.0);
                    let high = shape(raw_high, 0.9, 14.0);
                    let mid = (rms * 1.15 - 0.30 * low - 0.22 * high).clamp(0.0, 1.0);
                    // Punchy attack and lively decay so syllables visibly deform the Pentachoron.
                    let blend = |cur: f32, target: f32| -> f32 {
                        if target > cur {
                            cur * 0.22 + target * 0.78
                        } else {
                            cur * 0.72 + target * 0.28
                        }
                    };
                    smooth_rms = blend(smooth_rms, rms);
                    smooth_low = blend(smooth_low, low);
                    smooth_mid = blend(smooth_mid, mid);
                    smooth_high = blend(smooth_high, high);
                    metrics.store(smooth_rms, smooth_low, smooth_mid, smooth_high);

                    if let Some(ref tx) = segment_tx {
                        if smooth_rms > 0.14 {
                            saw_speech_in_seg = true;
                            silence_frames = 0;
                        } else if smooth_rms <= 0.10 {
                            silence_frames = silence_frames.saturating_add(1);
                        }
                        let cut = pcm.len() & !1;
                        let seg_bytes = cut.saturating_sub(seg_start);
                        // Commit completed clauses at natural pauses (or max 7s unbroken run)
                        // so words stream live and stop latency only covers the final tail.
                        let should_emit = saw_speech_in_seg
                            && ((seg_bytes >= 51_200 && silence_frames >= 14) // >= 1.6s + >= 280 ms pause
                                || (seg_bytes >= 144_000 && silence_frames >= 5) // >= 4.5s + >= 100 ms breath
                                || seg_bytes >= 224_000); // >= 7.0s unbroken speech
                        if should_emit {
                            if let Some(slice) = pcm.get(seg_start..cut) {
                                if tx.send(slice.to_vec()).is_ok() {
                                    seg_start = cut;
                                    committed_bytes.store(cut, Ordering::Release);
                                    saw_speech_in_seg = false;
                                    silence_frames = 0;
                                }
                            }
                        }
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                continue;
            }
            Err(_) => break,
        }
    }

    // Clear PID before reaping so no stale PID can ever be signaled.
    child_pid.store(0, Ordering::Release);
    if !saw_eof {
        let _ = child.kill();
    }
    let _ = child.wait();
    pcm.truncate(pcm.len() & !1);
    pcm
}

fn raw_pcm_band_rms(bytes: &[u8], lp_state: &mut f32, prev_sample: &mut f32) -> (f32, f32, f32) {
    let samples = bytes.len() / 2;
    if samples == 0 {
        return (0.0, 0.0, 0.0);
    }
    let mut sum_sq = 0.0f32;
    let mut low_sq = 0.0f32;
    let mut high_sq = 0.0f32;
    let alpha_lp = 0.12f32; // ~300 Hz low-pass at 16 kHz

    for pair in bytes.as_chunks::<2>().0 {
        let s = i16::from_le_bytes(*pair) as f32 / 32768.0;
        sum_sq += s * s;
        *lp_state += alpha_lp * (s - *lp_state);
        low_sq += (*lp_state) * (*lp_state);
        let diff = s - *prev_sample;
        high_sq += diff * diff;
        *prev_sample = s;
    }

    let inv_n = 1.0 / (samples as f32);
    (
        (sum_sq * inv_n).sqrt(),
        (low_sq * inv_n).sqrt(),
        (high_sq * inv_n).sqrt(),
    )
}

/// Compute normalized `(rms, low, mid, high)` energy in pure `f32` arithmetic.
pub fn analyze_pcm_frame(
    bytes: &[u8],
    lp_state: &mut f32,
    prev_sample: &mut f32,
) -> (f32, f32, f32, f32) {
    let (raw_rms, raw_low, raw_high) = raw_pcm_band_rms(bytes, lp_state, prev_sample);
    let shape = |v: f32, gain: f32| -> f32 { (v * gain).min(1.0).powf(0.55) };
    let rms = shape(raw_rms, 14.0);
    let low = shape(raw_low, 17.0);
    let high = shape(raw_high, 12.0);
    let mid = (rms * 1.15 - 0.30 * low - 0.22 * high).clamp(0.0, 1.0);
    (rms, low, mid, high)
}

/// Normalize quiet speech in-place using 90th-percentile 20 ms frame RMS with
/// a soft `tanh` limiter (capped at 24x gain). Using frame RMS instead of
/// single-sample peak ensures loud 5 ms keyboard clicks (`Space`/`Enter`) do
/// not prevent quiet laptop-mic speech from being boosted, while leaving
/// digital silence and already-loud speech untouched.
pub fn normalize_pcm_s16le(pcm: &mut [u8]) {
    const FRAME_SAMPLES: usize = 320; // 20 ms at 16 kHz
    let sample_pairs = pcm.as_chunks::<2>().0;
    if sample_pairs.is_empty() {
        return;
    }

    let mut frame_rms = Vec::with_capacity(sample_pairs.len() / FRAME_SAMPLES + 1);
    for frame in sample_pairs.chunks(FRAME_SAMPLES) {
        if frame.is_empty() {
            continue;
        }
        let mut sum_sq = 0.0f32;
        for pair in frame {
            let s = i16::from_le_bytes(*pair) as f32 / 32768.0;
            sum_sq += s * s;
        }
        frame_rms.push((sum_sq / (frame.len() as f32)).sqrt());
    }
    if frame_rms.is_empty() {
        return;
    }
    frame_rms.sort_by(f32::total_cmp);
    let idx = ((frame_rms.len() - 1) * 90) / 100;
    let p90 = frame_rms.get(idx).copied().unwrap_or(0.0);
    if !(0.0015..0.16).contains(&p90) {
        return;
    }
    let gain = (0.16 / p90).min(24.0);
    for pair in pcm.as_chunks_mut::<2>().0 {
        let v = (i16::from_le_bytes(*pair) as f32 / 32768.0) * gain;
        let limited = v.tanh() * 0.96;
        let scaled = (limited * 32768.0)
            .round()
            .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        *pair = scaled.to_le_bytes();
    }
}

/// Return `(duration_secs, peak_dbfs)` for raw 16 kHz mono s16le PCM bytes.
pub fn pcm_stats(pcm: &[u8]) -> (f32, f32) {
    let pairs = pcm.as_chunks::<2>().0;
    let dur = (pairs.len() as f32) / (VOICE_SAMPLE_RATE as f32);
    let mut peak: i32 = 0;
    for pair in pairs {
        let s = i16::from_le_bytes(*pair) as i32;
        peak = peak.max(s.abs());
    }
    let peak_f = (peak as f32) / 32768.0;
    let peak_db = if peak_f > 0.0 {
        20.0 * peak_f.log10()
    } else {
        -96.0
    };
    (dur, peak_db)
}

/// Return `(duration_secs, peak_dbfs)` for a 16 kHz mono s16le WAV buffer.
pub fn wav_stats(wav_bytes: &[u8]) -> (f32, f32) {
    pcm_stats(wav_bytes.get(44..).unwrap_or(&[]))
}

/// Validate that a byte slice begins with a standard RIFF/WAVE header.
pub fn is_valid_wav_header(wav_bytes: &[u8]) -> bool {
    wav_bytes.len() >= 44 && &wav_bytes[0..4] == b"RIFF" && &wav_bytes[8..12] == b"WAVE"
}

/// Fast check that a 16-bit mono WAV has a valid RIFF/WAVE header, at least
/// 100 ms of audio, and a non-zero signal above digital silence, avoiding
/// wasted STT calls or non-WAV uploads.
pub fn wav_has_audible_signal(wav_bytes: &[u8]) -> bool {
    const MIN_PCM_BYTES: usize = 3_200; // 100 ms at 16 kHz mono s16le
    if !is_valid_wav_header(wav_bytes) || wav_bytes.len() < 44 + MIN_PCM_BYTES {
        return false;
    }
    let payload = &wav_bytes[44..];
    let mut peak: i32 = 0;
    for pair in payload.as_chunks::<2>().0 {
        let s = i16::from_le_bytes(*pair) as i32;
        peak = peak.max(s.abs());
        if peak >= 64 {
            return true;
        }
    }
    false
}

const MAX_WAV_CHANNELS: u16 = u16::MAX / 2;

/// Wrap raw 16-bit little-endian PCM into a standard RIFF WAVE byte buffer.
pub fn pcm_s16le_to_wav(pcm: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    let channels = channels.clamp(1, MAX_WAV_CHANNELS);
    let block_align = channels.saturating_mul(2).max(2);
    let byte_rate = sample_rate
        .saturating_mul(channels as u32)
        .saturating_mul(2);
    let aligned_len = pcm.len() - (pcm.len() % (block_align as usize));
    let pcm = &pcm[..aligned_len];
    let data_len = u32::try_from(pcm.len()).unwrap_or(u32::MAX);
    let riff_len = 36u32.saturating_add(data_len);

    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// Layer 1: Ranked workspace vocabulary for biasing STT and deterministic snapping.
#[derive(Debug, Clone, Default)]
pub struct RepoLexicon {
    pub workspace: PathBuf,
    pub terms: Vec<String>,
    pub file_index: Vec<String>,
}

fn sanitize_lexicon_term(raw: &str) -> String {
    raw.chars()
        .filter(|&c| c != '\0' && c != '\r' && c != '\n')
        .collect::<String>()
        .trim()
        .to_string()
}

fn is_hidden_or_secret_path(path: &str) -> bool {
    let cleaned = path.trim().trim_matches('"');
    cleaned.split(['/', '\\']).any(|comp| {
        let c = comp.trim();
        !c.is_empty() && c.starts_with('.')
    })
}

impl RepoLexicon {
    /// Build a compact lexicon from workspace files, dirty git paths, recent
    /// conversation terms, Morpheus slash commands, and user glossary.
    pub fn build(workspace: &Path, recent_terms: &[String]) -> Self {
        let mut seen = HashSet::new();
        let mut terms = Vec::with_capacity(MAX_LEXICON_TERMS);
        let mut push_term = |raw: &str| {
            let cleaned = sanitize_lexicon_term(raw);
            if cleaned.len() < 2 || cleaned.len() > 64 || terms.len() >= MAX_LEXICON_TERMS {
                return;
            }
            let key = cleaned.to_ascii_lowercase();
            if seen.insert(key) {
                terms.push(cleaned);
            }
        };

        // Tier 1: Recent conversation terms + workspace name.
        if let Some(name) = workspace.file_name().and_then(|n| n.to_str()) {
            if !name.starts_with('.') {
                push_term(name);
            }
        }
        for t in recent_terms {
            push_term(t);
        }

        // Index workspace files (fast bounded walk, skipping heavy build dirs).
        let mut file_index = Vec::new();
        collect_workspace_files(workspace, workspace, 0, &mut file_index);

        // Tier 1b: Dirty git paths if inside a repo (strictly excluding dotfiles/secrets).
        if let Ok(out) = Command::new("git")
            .args(["-C", &workspace.to_string_lossy(), "status", "--porcelain"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            if out.status.success() {
                for line in String::from_utf8_lossy(&out.stdout).lines().take(30) {
                    let raw_part = line.get(3..).unwrap_or("").trim();
                    let path_part = raw_part
                        .rsplit_once(" -> ")
                        .map(|(_, dst)| dst)
                        .unwrap_or(raw_part)
                        .trim_matches('"');
                    if !path_part.is_empty() && !is_hidden_or_secret_path(path_part) {
                        push_term(path_part);
                        if let Some(fname) =
                            Path::new(path_part).file_name().and_then(|n| n.to_str())
                        {
                            if !fname.starts_with('.') {
                                push_term(fname);
                            }
                        }
                    }
                }
            }
        }

        // Tier 2: Top-level entries, Morpheus slash commands, harness names.
        for path in file_index.iter().take(60) {
            if let Some(fname) = Path::new(path).file_name().and_then(|n| n.to_str()) {
                push_term(fname);
            }
        }
        for builtin in [
            "morpheus",
            "claude",
            "codex",
            "opencode",
            "reasonix",
            "agy",
            "tmux",
            "worktree",
            "checkpoint",
            "stash",
            "rusqlite",
            "ratatui",
            "cargo",
            "clippy",
            "async",
            "Cargo.toml",
            "/worktree",
            "/diff",
            "/undo",
            "/naked",
            "/plan",
            "/stash",
            "/skills",
            "/resume",
            "/models",
        ] {
            push_term(builtin);
        }

        // Tier 3: Optional user personal glossary (`~/.config/morpheus/voice_glossary.txt`).
        if let Some(glossary_path) = voice_glossary_path() {
            if let Ok(text) = std::fs::read_to_string(glossary_path) {
                for line in text.lines() {
                    let line = line.trim();
                    if !line.is_empty() && !line.starts_with('#') {
                        push_term(line);
                    }
                }
            }
        }

        Self {
            workspace: workspace.to_path_buf(),
            terms,
            file_index,
        }
    }

    /// Format a concise `prompt` / `initial_prompt` string (<900 chars) for STT biasing.
    pub fn as_stt_prompt(&self) -> String {
        let mut out = String::from("Software engineering prompt. Key terms: ");
        let mut emitted = 0usize;
        for raw_term in &self.terms {
            let term = sanitize_lexicon_term(raw_term);
            if term.is_empty() {
                continue;
            }
            if out.len() + term.len() + 2 > 880 {
                break;
            }
            if emitted > 0 {
                out.push_str(", ");
            }
            out.push_str(&term);
            emitted += 1;
        }
        out
    }
}

fn voice_glossary_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(
            PathBuf::from(xdg)
                .join("morpheus")
                .join("voice_glossary.txt"),
        );
    }
    std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|h| {
        PathBuf::from(h)
            .join(".config")
            .join("morpheus")
            .join("voice_glossary.txt")
    })
}

fn collect_workspace_files(root: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > 4 || out.len() >= MAX_INDEXED_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_INDEXED_FILES {
            break;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.')
            || matches!(
                name_str.as_ref(),
                "target" | "node_modules" | "dist" | "build" | "__pycache__" | ".git"
            )
        {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_workspace_files(root, &path, depth + 1, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

/// Result of Layer 2 deterministic snapping + flow-control intent parsing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceIntent {
    pub raw_text: String,
    pub cleaned_text: String,
    pub actions: Vec<StashAction>,
    pub target_mode_override: Option<StashTargetMode>,
    pub worktree_name: Option<String>,
    pub harness_override: Option<String>,
    pub stash_hint: bool,
}

impl VoiceIntent {
    /// Compact 1-line preview string shown beneath the Pentachoron when control
    /// actions were detected.
    pub fn action_preview(&self) -> Option<String> {
        if self.actions.is_empty() {
            return None;
        }
        let parts: Vec<String> = self
            .actions
            .iter()
            .map(|a| match a {
                StashAction::NewWorktree { name } => format!("/worktree new {name}"),
                StashAction::SwapHarness { harness } => format!("/swap {harness}"),
                StashAction::SlashCommand { command } => command.clone(),
                StashAction::Prompt { text } => {
                    let short: String = text.chars().take(60).collect();
                    if text.chars().count() > 60 {
                        format!("\"{short}...\"")
                    } else {
                        format!("\"{short}\"")
                    }
                }
            })
            .collect();
        Some(parts.join("  ->  "))
    }
}

/// Layer 2: Fast (<1 ms), zero-hallucination deterministic code-snapping and
/// spoken flow-control parsing.
pub fn snap_and_parse_intent(raw: &str, lexicon: &RepoLexicon) -> VoiceIntent {
    let raw_trimmed = raw.trim().to_string();
    let mut text = raw_trimmed.clone();

    // 1. Common phonetic collisions in coding speech.
    for (bad, good) in [
        ("tee mugs", "tmux"),
        ("tea mugs", "tmux"),
        ("t mux", "tmux"),
        ("morpheus run time", "morpheus-runtime"),
        ("morpheus cli", "morpheus-cli"),
        ("morpheus core", "morpheus-core"),
        ("cargo dot toml", "Cargo.toml"),
        ("a sink", "async"),
    ] {
        text = replace_case_insensitive(&text, bad, good);
    }

    // 2. Spoken slash command at the start ("slash diff", "slash worktree foo").
    let lower = text.to_ascii_lowercase();
    for cmd in [
        "worktree", "diff", "undo", "naked", "plan", "stash", "skills", "resume", "models", "swap",
        "status", "verify", "help",
    ] {
        let prefix = format!("slash {cmd}");
        if lower == prefix || lower.starts_with(&format!("{prefix} ")) {
            let rest = text[prefix.len()..].trim_start();
            text = if rest.is_empty() {
                format!("/{cmd}")
            } else {
                format!("/{cmd} {rest}")
            };
            break;
        }
    }

    // 3. Spoken `<stem> dot <ext>` snapped against unique repo paths.
    text = snap_spoken_extensions(&text, &lexicon.file_index);

    // 4. Parse lightweight flow-control directives.
    let mut actions = Vec::new();
    let mut target_mode_override = None;
    let mut worktree_name = None;
    let mut harness_override = None;
    let mut stash_hint = false;
    let mut prompt_body = text.clone();

    let lower_now = prompt_body.to_ascii_lowercase();
    if lower_now.starts_with("stash ") || lower_now.starts_with("queue ") {
        stash_hint = true;
        if let Some((_, rest)) = prompt_body.split_once(' ') {
            prompt_body = rest.trim().to_string();
        }
    }

    if let Some((wt, rest)) = extract_worktree_directive(&prompt_body) {
        target_mode_override = Some(StashTargetMode::NewWorktree);
        worktree_name = Some(wt.clone());
        actions.push(StashAction::NewWorktree { name: wt });
        prompt_body = rest;
    }

    if let Some((harness, rest)) = extract_harness_directive(&prompt_body) {
        harness_override = Some(harness.clone());
        actions.push(StashAction::SwapHarness { harness });
        prompt_body = rest;
    }

    let cleaned_text = prompt_body.trim().to_string();
    if !actions.is_empty() && !cleaned_text.is_empty() {
        if cleaned_text.starts_with('/') {
            actions.push(StashAction::SlashCommand {
                command: cleaned_text.clone(),
            });
        } else {
            actions.push(StashAction::Prompt {
                text: cleaned_text.clone(),
            });
        }
    }

    VoiceIntent {
        raw_text: raw_trimmed,
        cleaned_text: if cleaned_text.is_empty() {
            text
        } else {
            cleaned_text
        },
        actions,
        target_mode_override,
        worktree_name,
        harness_override,
        stash_hint,
    }
}

fn replace_case_insensitive(input: &str, needle: &str, replacement: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    if !lower.contains(&needle_lower) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(pos) = lower[cursor..].find(&needle_lower) {
        let abs = cursor + pos;
        let before_ok = abs == 0 || !input.as_bytes()[abs - 1].is_ascii_alphanumeric();
        let after_idx = abs + needle_lower.len();
        let after_ok =
            after_idx == input.len() || !input.as_bytes()[after_idx].is_ascii_alphanumeric();
        out.push_str(&input[cursor..abs]);
        if before_ok && after_ok {
            out.push_str(replacement);
        } else {
            out.push_str(&input[abs..after_idx]);
        }
        cursor = after_idx;
    }
    out.push_str(&input[cursor..]);
    out
}

fn snap_spoken_extensions(input: &str, file_index: &[String]) -> String {
    let tokens: Vec<&str> = input.split_whitespace().collect();
    if tokens.len() < 3 {
        return input.to_string();
    }
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        if i + 2 < tokens.len() && tokens[i + 1].eq_ignore_ascii_case("dot") {
            let ext_raw = tokens[i + 2].trim_end_matches([',', '.', ';', '?']);
            let trailing = &tokens[i + 2][ext_raw.len()..];
            if matches!(
                ext_raw.to_ascii_lowercase().as_str(),
                "rs" | "toml" | "json" | "md" | "ts" | "tsx" | "js" | "py" | "nix" | "sh" | "sql"
            ) {
                let stem = tokens[i].trim_start_matches('@');
                let candidate = format!("{stem}.{ext_raw}");
                let candidate_lower = candidate.to_ascii_lowercase();
                let matches: Vec<&String> = file_index
                    .iter()
                    .filter(|p| {
                        Path::new(p)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|f| f.eq_ignore_ascii_case(&candidate_lower))
                    })
                    .collect();
                let resolved = if matches.len() == 1 {
                    format!("@{}{trailing}", matches[0])
                } else {
                    format!("{candidate}{trailing}")
                };
                out.push(resolved);
                i += 3;
                continue;
            }
        }
        out.push(tokens[i].to_string());
        i += 1;
    }
    out.join(" ")
}

fn extract_worktree_directive(input: &str) -> Option<(String, String)> {
    let lower = input.to_ascii_lowercase();
    for prefix in [
        "new worktree called ",
        "new worktree ",
        "spin up a worktree called ",
        "spin up a worktree for ",
        "spin up worktree ",
    ] {
        if let Some(rest_lower) = lower.strip_prefix(prefix) {
            let rest = input[prefix.len()..].trim_start();
            let mut words = rest.split_whitespace();
            let raw_name = words.next()?;
            let clean_name: String = raw_name
                .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
                .to_ascii_lowercase();
            if !is_safe_worktree_slug(&clean_name) {
                return None;
            }
            let remainder = rest
                .strip_prefix(raw_name)
                .unwrap_or("")
                .trim_start_matches(|c: char| c.is_whitespace() || c == ',' || c == '.')
                .trim_start_matches("and ")
                .trim_start_matches("then ")
                .trim()
                .to_string();
            let _ = rest_lower;
            return Some((clean_name, remainder));
        }
    }
    None
}

fn extract_harness_directive(input: &str) -> Option<(String, String)> {
    let lower = input.to_ascii_lowercase();
    let harnesses = [
        "codex", "claude", "opencode", "reasonix", "morpheus", "agy", "pi",
    ];
    for prefix in ["hand it to ", "hand to ", "switch to ", "use ", "send to "] {
        if lower.starts_with(prefix) {
            let rest = input[prefix.len()..].trim_start();
            let first = rest.split_whitespace().next()?;
            let clean = first
                .trim_matches(|c: char| !c.is_ascii_alphanumeric())
                .to_ascii_lowercase();
            if harnesses.contains(&clean.as_str()) {
                let remainder = rest
                    .strip_prefix(first)
                    .unwrap_or("")
                    .trim_start_matches(|c: char| c.is_whitespace() || c == ',' || c == '.')
                    .trim_start_matches("and ")
                    .trim_start_matches("to ")
                    .trim()
                    .to_string();
                return Some((clean, remainder));
            }
        }
    }
    None
}

/// Configuration for the OpenAI-compatible HTTP STT adapter.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SttEndpoint {
    pub label: String,
    pub url: String,
    pub model: String,
    pub api_key: Option<String>,
}

/// Discover a local ggml whisper model file on disk, preferring higher-accuracy
/// turbo/medium/small models when multiple are present.
pub fn discover_local_whisper_model() -> Option<PathBuf> {
    for env_var in ["MORPHEUS_WHISPER_MODEL", "WHISPER_MODEL"] {
        if let Some(val) = std::env::var_os(env_var).filter(|v| !v.is_empty()) {
            let p = PathBuf::from(val);
            if p.is_file() {
                return Some(p);
            }
        }
    }

    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)?;
    let mut dirs = vec![
        home.join(".local/share/morpheus/whisper"),
        home.join(".cache/morpheus/whisper"),
        home.join(".cache/whisper"),
        home.join(".cache/openwhispr/whisper-models"),
        home.join(".local/share/whisper.cpp"),
        home.join(".local/share/whisper"),
    ];
    if let Some(xdg_data) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        dirs.insert(0, PathBuf::from(xdg_data).join("morpheus/whisper"));
    }

    let mut found = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".bin") && (lower.contains("ggml") || lower.contains("whisper")) {
                let rank = if lower.contains("large-v3-turbo") || lower.contains("turbo") {
                    0
                } else if lower.contains("large") {
                    1
                } else if lower.contains("medium") {
                    2
                } else if lower.contains("small") {
                    3
                } else if lower.contains("base") {
                    4
                } else {
                    5
                };
                found.push((rank, path));
            }
        }
    }
    found.sort_by_key(|(rank, _)| *rank);
    found.into_iter().next().map(|(_, p)| p)
}

fn whisper_server_reachable() -> bool {
    std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], 8178)),
        Duration::from_millis(15),
    )
    .is_ok()
}

/// Spawn local `whisper-server` on demand if installed and a local ggml model
/// exists. Non-blocking when called via [`prewarm_local_stt`]; zero startup cost
/// when voice is never triggered.
fn spawn_local_whisper_server() -> bool {
    if whisper_server_reachable() {
        return true;
    }
    let Some(model_path) = discover_local_whisper_model() else {
        return false;
    };
    let threads = thread::available_parallelism()
        .map(|n| n.get().clamp(4, 8))
        .unwrap_or(4)
        .to_string();
    // Deliberately omit `--suppress-nst` (forces "you" hallucinations on tones)
    // and `-nf` (keeps Whisper's temperature fallback for quiet/noisy laptop mics).
    Command::new("whisper-server")
        .args([
            "--host",
            "127.0.0.1",
            "--port",
            "8178",
            "-t",
            &threads,
            "-bo",
            "1",
            "-nt",
            "-m",
        ])
        .arg(&model_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

/// Fire-and-forget prewarm called the instant `Ctrl+Space` opens the Pentachoron,
/// so local `whisper-server` loads its model *while* the user is speaking.
pub fn prewarm_local_stt() {
    if std::env::var_os("MORPHEUS_STT_URL").is_some() || whisper_server_reachable() {
        return;
    }
    let _ = thread::Builder::new()
        .name("morpheus-stt-prewarm".into())
        .spawn(|| {
            let _ = spawn_local_whisper_server();
        });
}

/// Resolve the best available free-first STT endpoint:
/// 1. Explicit `MORPHEUS_STT_URL` env override.
/// 2. Local `whisper-server` at `http://127.0.0.1:8178/inference` (auto-spawned on demand if installed + model found).
/// 3. Groq free tier (`GROQ_API_KEY`) -> `whisper-large-v3-turbo`.
/// 4. OpenAI BYOK (`OPENAI_API_KEY`) -> `gpt-4o-transcribe`.
pub fn resolve_stt_endpoint() -> Result<SttEndpoint> {
    if let Some(url) = std::env::var_os("MORPHEUS_STT_URL").filter(|v| !v.is_empty()) {
        let model = std::env::var("MORPHEUS_STT_MODEL")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "whisper-large-v3-turbo".to_string());
        let api_key = std::env::var("MORPHEUS_STT_API_KEY")
            .ok()
            .filter(|v| !v.is_empty());
        return Ok(SttEndpoint {
            label: "custom-stt".into(),
            url: url.to_string_lossy().into_owned(),
            model,
            api_key,
        });
    }

    // Check if local whisper-server is already listening, or auto-spawn it on demand.
    if whisper_server_reachable() {
        return Ok(SttEndpoint {
            label: "local-whisper".into(),
            url: "http://127.0.0.1:8178/inference".into(),
            model: "whisper-large-v3-turbo".into(),
            api_key: None,
        });
    }
    if spawn_local_whisper_server() {
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if whisper_server_reachable() {
                return Ok(SttEndpoint {
                    label: "local-whisper".into(),
                    url: "http://127.0.0.1:8178/inference".into(),
                    model: "whisper-large-v3-turbo".into(),
                    api_key: None,
                });
            }
            thread::sleep(Duration::from_millis(40));
        }
    }

    let secrets = SecretStore::load().ok();
    let lookup = |env_name: &str| -> Option<String> {
        std::env::var(env_name)
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| {
                secrets
                    .as_ref()
                    .and_then(|s| s.get(env_name))
                    .filter(|v| !v.is_empty())
                    .map(str::to_string)
            })
    };

    if let Some(key) = lookup("GROQ_API_KEY") {
        return Ok(SttEndpoint {
            label: "groq-whisper-turbo".into(),
            url: "https://api.groq.com/openai/v1/audio/transcriptions".into(),
            model: "whisper-large-v3-turbo".into(),
            api_key: Some(key),
        });
    }

    if let Some(key) = lookup("OPENAI_API_KEY") {
        return Ok(SttEndpoint {
            label: "openai-transcribe".into(),
            url: "https://api.openai.com/v1/audio/transcriptions".into(),
            model: "gpt-4o-transcribe".into(),
            api_key: Some(key),
        });
    }

    Err(RuntimeError::Adapter(
        "no STT backend configured: start local `whisper-server --port 8178`, set GROQ_API_KEY (free tier), set OPENAI_API_KEY, or set MORPHEUS_STT_URL".into(),
    ))
}

/// Transcribe a WAV buffer via an OpenAI-compatible `/v1/audio/transcriptions`
/// (or local `whisper-server` `/inference`) endpoint using `ureq`, returning
/// `(sanitized_text, raw_text)` for actionable diagnostics when no speech is found.
pub fn transcribe_wav_with_raw(
    endpoint: &SttEndpoint,
    wav_bytes: &[u8],
    lexicon: &RepoLexicon,
) -> Result<(String, String)> {
    if !wav_has_audible_signal(wav_bytes) {
        return Ok((String::new(), String::new()));
    }
    let boundary = "----MorpheusVoiceBoundary7MA4YWxkTrZu0gW";
    // Local whisper.cpp base/small models slow down ~2-3x and emit punctuation
    // hallucinations on silence when given an 880-char initial_prompt; Layer 2
    // `snap_and_parse_intent` still snaps repo files/terms locally in <1 ms.
    let prompt = if endpoint.label == "local-whisper" {
        String::new()
    } else {
        lexicon.as_stt_prompt()
    };
    let body = build_multipart_stt_body(boundary, &endpoint.model, &prompt, wav_bytes);

    let agent = crate::providers::shared_http_agent();
    let mut req = agent
        .post(&endpoint.url)
        .config()
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .header(
            "Content-Type",
            &format!("multipart/form-data; boundary={boundary}"),
        );
    if let Some(ref key) = endpoint.api_key {
        req = req.header("Authorization", &format!("Bearer {key}"));
    }

    let resp = match crate::http::send_bytes_ureq(req, &body) {
        Ok(resp) => resp,
        Err(crate::http::SafeUreqError::Status(code, resp)) => {
            let detail = crate::http::read_response_string(*resp).unwrap_or_default();
            let detail = scrub_secret(&detail, endpoint.api_key.as_deref());
            return Err(RuntimeError::Adapter(format!(
                "STT request ({}) failed: HTTP {code}: {}",
                endpoint.label,
                detail.trim()
            )));
        }
        Err(crate::http::SafeUreqError::Transport(e)) => {
            let msg = scrub_secret(&e.to_string(), endpoint.api_key.as_deref());
            return Err(RuntimeError::Adapter(format!(
                "STT request ({}) failed: {msg}",
                endpoint.label
            )));
        }
        Err(crate::http::SafeUreqError::MalformedResponse(reason)) => {
            let msg = scrub_secret(&reason, endpoint.api_key.as_deref());
            return Err(RuntimeError::Adapter(format!(
                "STT request ({}) failed: {msg}",
                endpoint.label
            )));
        }
    };
    let text = crate::http::read_response_string(resp).map_err(|e| {
        let msg = scrub_secret(&e.to_string(), endpoint.api_key.as_deref());
        RuntimeError::Adapter(format!("read STT response: {msg}"))
    })?;

    let json: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
        RuntimeError::Adapter(format!(
            "invalid STT JSON response ({}): {e}",
            endpoint.label
        ))
    })?;
    let raw = json.get("text").and_then(|v| v.as_str()).ok_or_else(|| {
        RuntimeError::Adapter(format!(
            "STT response ({}) missing string \"text\" field",
            endpoint.label
        ))
    })?;
    Ok((sanitize_stt_transcript(raw), raw.trim().to_string()))
}

/// Transcribe a WAV buffer via an OpenAI-compatible `/v1/audio/transcriptions`
/// (or local `whisper-server` `/inference`) endpoint using `ureq`.
pub fn transcribe_wav(
    endpoint: &SttEndpoint,
    wav_bytes: &[u8],
    lexicon: &RepoLexicon,
) -> Result<String> {
    transcribe_wav_with_raw(endpoint, wav_bytes, lexicon).map(|(cleaned, _)| cleaned)
}

fn scrub_secret(msg: &str, secret: Option<&str>) -> String {
    match secret.filter(|s| !s.is_empty()) {
        Some(key) => msg.replace(key, "[REDACTED]"),
        None => msg.to_string(),
    }
}

fn is_safe_worktree_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn strip_terminal_escapes_and_controls(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI sequence: ESC [ <params/intermediates> <final 0x40..=0x7E>
                    i += 1;
                    while i < bytes.len() {
                        let c = bytes[i];
                        i += 1;
                        if (0x40..=0x7e).contains(&c) {
                            break;
                        }
                    }
                }
                b']' => {
                    // OSC sequence: ESC ] ... (BEL 0x07 | ST ESC \)
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                b'P' | b'^' | b'_' | b'X' => {
                    // DCS / PM / APC / SOS terminated by ST (ESC \)
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => {
                    // Two-byte ESC sequence
                    i += 1;
                }
            }
            continue;
        }
        if let Some(ch) = raw[i..].chars().next() {
            i += ch.len_utf8();
            if ch == '\t' || ch == '\n' {
                out.push(' ');
            } else if ch.is_control() {
                // Drop C0 (\0, \x07, \x08, \r, etc.), DEL (0x7f), and C1 controls.
                continue;
            } else {
                out.push(ch);
            }
        } else {
            break;
        }
    }
    out
}

/// Strip ANSI/OSC terminal escapes, C0 control characters, and standalone
/// Whisper non-speech sound-effect/silence markers (such as `[BANG]`,
/// `[BLANK_AUDIO]`, `(silence)`, `[MUSIC]`) while preserving real speech and
/// code syntax (such as `array[0]` or `[TODO]`).
pub fn sanitize_stt_transcript(raw: &str) -> String {
    let stripped = strip_terminal_escapes_and_controls(raw);
    let raw = stripped.as_str();
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;

    while i < bytes.len() {
        let open = bytes[i];
        let close = match open {
            b'[' => Some(b']'),
            b'(' => Some(b')'),
            b'*' => Some(b'*'),
            _ => None,
        };
        let at_start_boundary = i == 0
            || bytes[i - 1].is_ascii_whitespace()
            || matches!(bytes[i - 1], b',' | b'.' | b';' | b':' | b'!' | b'?');

        if let (Some(close_ch), true) = (close, at_start_boundary) {
            if let Some(rel_end) = bytes[i + 1..].iter().position(|&b| b == close_ch) {
                let end = i + 1 + rel_end;
                let at_end_boundary = end + 1 == bytes.len()
                    || bytes[end + 1].is_ascii_whitespace()
                    || matches!(bytes[end + 1], b',' | b'.' | b';' | b':' | b'!' | b'?');
                if at_end_boundary {
                    if let Some(inner) = raw.get(i + 1..end) {
                        if is_whisper_non_speech_tag(inner) {
                            i = end + 1;
                            continue;
                        }
                    }
                }
            }
        }

        if let Some(ch) = raw[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    let cleaned = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if !cleaned.chars().any(char::is_alphanumeric) {
        return String::new();
    }
    cleaned
}

fn is_whisper_non_speech_tag(inner: &str) -> bool {
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed
        .chars()
        .all(|c| c.is_whitespace() || matches!(c, '♪' | '♫' | '♬' | '♩'))
    {
        return true;
    }
    let normalized = trimmed
        .chars()
        .map(|c| match c {
            '_' | '-' => ' ',
            _ => c.to_ascii_lowercase(),
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    matches!(
        normalized.as_str(),
        "blank audio"
            | "silence"
            | "no speech"
            | "bang"
            | "music"
            | "applause"
            | "laughter"
            | "inaudible"
            | "cough"
            | "coughing"
            | "sigh"
            | "sighing"
            | "breathing"
            | "clicking"
            | "click"
            | "static"
            | "noise"
            | "background noise"
            | "buzzing"
            | "beeping"
            | "beep"
            | "thud"
            | "pop"
            | "clapping"
            | "cheering"
            | "footsteps"
            | "typing"
            | "keyboard"
            | "sound"
            | "sfx"
    )
}

fn build_multipart_stt_body(
    boundary: &str,
    model: &str,
    prompt: &str,
    wav_bytes: &[u8],
) -> Vec<u8> {
    let mut body = Vec::with_capacity(wav_bytes.len() + prompt.len() + 512);
    let push_field = |buf: &mut Vec<u8>, name: &str, value: &str| {
        buf.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        buf.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
        );
        buf.extend_from_slice(value.as_bytes());
        buf.extend_from_slice(b"\r\n");
    };
    push_field(&mut body, "model", model);
    push_field(&mut body, "response_format", "json");
    push_field(&mut body, "temperature", "0.0");
    if !prompt.is_empty() {
        push_field(&mut body, "prompt", prompt);
    }
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"voice.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
    );
    body.extend_from_slice(wav_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_metrics_round_trip_without_locks() {
        let m = AtomicVoiceMetrics::new();
        assert!(!m.snapshot().mic_ready);
        m.store(0.5, 0.25, 0.75, 1.0);
        let snap = m.snapshot();
        assert!(snap.mic_ready);
        assert!((snap.rms - 0.5).abs() < 0.001);
        assert!((snap.low - 0.25).abs() < 0.001);
        assert!((snap.mid - 0.75).abs() < 0.001);
        assert!((snap.high - 1.0).abs() < 0.001);
    }

    #[test]
    fn wav_header_matches_pcm_payload_size() {
        let pcm = vec![0u8; 640];
        let wav = pcm_s16le_to_wav(&pcm, 16_000, 1);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 44 + 640);
    }

    #[test]
    fn wav_header_aligns_odd_pcm_length() {
        let pcm = vec![0u8; 641];
        let wav = pcm_s16le_to_wav(&pcm, 16_000, 1);
        assert_eq!(wav.len(), 44 + 640);
        let data_len = u32::from_le_bytes(wav[40..44].try_into().unwrap());
        assert_eq!(data_len, 640);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn pipewire_capture_uses_raw_s16_mode() {
        let pulse_first = capture_candidates_for(true);
        assert_eq!(pulse_first[0].0, "parec");
        assert!(pulse_first[0].1.contains(&"--raw"));
        assert!(pulse_first[0].1.contains(&"--latency-msec=20"));

        let pw_first = capture_candidates_for(false);
        assert_eq!(pw_first[0].0, "pw-record");
        assert!(
            pw_first[0].1.contains(&"--raw"),
            "pw-record must pass --raw so PipeWire outputs raw s16le instead of big-endian .snd AU"
        );
        assert!(pw_first[0].1.contains(&"--latency"));
    }

    #[test]
    fn normalize_pcm_boosts_quiet_speech_even_with_key_clack_and_keeps_silence_silent() {
        // Digital silence stays silent.
        let mut silence = vec![0u8; 640];
        normalize_pcm_s16le(&mut silence);
        assert!(silence.iter().all(|&b| b == 0));

        // 20 frames (400 ms) of quiet speech (~0.02 amplitude = ~655) plus a
        // full-scale 5 ms keyboard clack (±28000) in the final frame.
        let mut quiet = Vec::with_capacity(20 * 320 * 2);
        for i in 0..(20 * 320) {
            let s: i16 = if (19 * 320..19 * 320 + 80).contains(&i) {
                if i % 2 == 0 {
                    28_000
                } else {
                    -28_000
                }
            } else if i % 2 == 0 {
                655
            } else {
                -655
            };
            quiet.extend_from_slice(&s.to_le_bytes());
        }
        normalize_pcm_s16le(&mut quiet);
        let speech_peak = quiet[5 * 640..6 * 640]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c).abs())
            .max()
            .unwrap();
        assert!(
            speech_peak > 4_000 && speech_peak <= 32_000,
            "unexpected boosted speech peak {speech_peak}"
        );
    }

    #[test]
    fn audible_signal_check_rejects_short_or_silent_wav() {
        let short = pcm_s16le_to_wav(&[0x40, 0x10].repeat(100), 16_000, 1);
        assert!(!wav_has_audible_signal(&short));

        let silent = pcm_s16le_to_wav(&vec![0u8; 4000], 16_000, 1);
        assert!(!wav_has_audible_signal(&silent));

        let mut speech_pcm = Vec::with_capacity(4000);
        for _ in 0..2000 {
            speech_pcm.extend_from_slice(&1200i16.to_le_bytes());
        }
        let speech = pcm_s16le_to_wav(&speech_pcm, 16_000, 1);
        assert!(wav_has_audible_signal(&speech));
    }

    #[test]
    fn sanitize_stt_filters_whisper_non_speech_but_keeps_code() {
        assert_eq!(sanitize_stt_transcript("[BANG]"), "");
        assert_eq!(sanitize_stt_transcript("  [BLANK_AUDIO]  "), "");
        assert_eq!(sanitize_stt_transcript("(silence)"), "");
        assert_eq!(sanitize_stt_transcript("[MUSIC] (applause) *sigh*"), "");
        assert_eq!(sanitize_stt_transcript(" . "), "");
        assert_eq!(sanitize_stt_transcript(" , "), "");
        assert_eq!(sanitize_stt_transcript("[typing] ..."), "");
        assert_eq!(
            sanitize_stt_transcript("[BLANK_AUDIO] fix ledger.rs [BANG]"),
            "fix ledger.rs"
        );
        assert_eq!(
            sanitize_stt_transcript("fix array[0] and [TODO] in voice.rs"),
            "fix array[0] and [TODO] in voice.rs"
        );
        assert_eq!(sanitize_stt_transcript("/diff"), "/diff");
    }

    #[test]
    fn multipart_body_sets_zero_temperature() {
        let wav = pcm_s16le_to_wav(&vec![0u8; 640], 16_000, 1);
        let body = build_multipart_stt_body("B", "m", "", &wav);
        let s = String::from_utf8_lossy(&body);
        assert!(s.contains("name=\"temperature\"\r\n\r\n0.0\r\n"));
        assert!(!s.contains("name=\"prompt\""));
    }

    #[test]
    fn deterministic_snapper_fixes_code_terms_paths_and_flow_control() {
        let lex = RepoLexicon {
            workspace: PathBuf::from("/tmp/morpheus"),
            terms: vec!["morpheus-runtime".into(), "ledger.rs".into()],
            file_index: vec![
                "morpheus-runtime/src/ledger.rs".into(),
                "morpheus-cli/src/tui/emblem.rs".into(),
            ],
        };

        let slash = snap_and_parse_intent("slash diff staged", &lex);
        assert_eq!(slash.cleaned_text, "/diff staged");

        let flow = snap_and_parse_intent(
            "spin up a worktree called voice-proto, hand it to codex, and fix ledger dot rs in morpheus run time",
            &lex,
        );
        assert_eq!(
            flow.target_mode_override,
            Some(StashTargetMode::NewWorktree)
        );
        assert_eq!(flow.worktree_name.as_deref(), Some("voice-proto"));
        assert_eq!(flow.harness_override.as_deref(), Some("codex"));
        assert_eq!(
            flow.cleaned_text,
            "fix @morpheus-runtime/src/ledger.rs in morpheus-runtime"
        );
        let preview = flow.action_preview().expect("action preview");
        assert!(preview.contains("/worktree new voice-proto"));
        assert!(preview.contains("/swap codex"));
    }

    #[test]
    fn inv_voice_1_pcm_s16le_to_wav_handles_extreme_channels_and_sample_rate() {
        // Previously panicked in release mode with divide-by-zero when channels = 32_768 (u16 overflow).
        let wav_high_ch = pcm_s16le_to_wav(&[0u8; 64], 16_000, 32_768);
        assert_eq!(&wav_high_ch[0..4], b"RIFF");
        assert_eq!(&wav_high_ch[8..12], b"WAVE");

        let wav_max = pcm_s16le_to_wav(&[1u8; 64], u32::MAX, u16::MAX);
        assert_eq!(&wav_max[0..4], b"RIFF");

        let wav_zero_ch = pcm_s16le_to_wav(&[0u8; 64], 16_000, 0);
        assert_eq!(wav_zero_ch.len(), 44 + 64);
    }

    #[test]
    fn inv_voice_1_directives_handle_unicode_and_repeated_whitespace_cleanly() {
        let lex = RepoLexicon::default();

        // Previously panicked on UTF-8 char boundary inside '\u{3000}'.
        let unicode = snap_and_parse_intent("use \u{3000}pi", &lex);
        assert_eq!(unicode.harness_override.as_deref(), Some("pi"));
        assert!(
            !unicode
                .actions
                .iter()
                .any(|a| matches!(a, crate::stash::StashAction::Prompt { .. })),
            "spurious Prompt action emitted: {:?}",
            unicode.actions
        );

        // Previously sliced rest[2..] into "pi" and pushed a bogus Prompt { text: "pi" }.
        let spaces = snap_and_parse_intent("use   pi", &lex);
        assert_eq!(spaces.harness_override.as_deref(), Some("pi"));
        assert!(
            !spaces
                .actions
                .iter()
                .any(|a| matches!(a, crate::stash::StashAction::Prompt { .. })),
            "spurious Prompt action emitted: {:?}",
            spaces.actions
        );

        // Worktree directive with Unicode and repeated spaces also slices cleanly.
        let wt = snap_and_parse_intent("new worktree \u{3000}  feat-x", &lex);
        assert_eq!(wt.worktree_name.as_deref(), Some("feat-x"));
        assert!(
            !wt.actions
                .iter()
                .any(|a| matches!(a, crate::stash::StashAction::Prompt { .. })),
            "spurious Prompt action emitted: {:?}",
            wt.actions
        );
    }

    #[test]
    fn inv_voice_trust_1_and_6_strict_stt_json_validation_and_wav_magic() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        // INV-VOICE-TRUST-6: Non-WAV binary buffer must fail wav_has_audible_signal
        // and must NOT be uploaded to the STT endpoint.
        let mut non_wav = Vec::new();
        while non_wav.len() < 4096 {
            non_wav.extend_from_slice(b"PRIVATE_NON_WAV_PAYLOAD_SECRET_DATA_");
        }
        assert!(
            !wav_has_audible_signal(&non_wav),
            "non-WAV binary buffer must never pass wav_has_audible_signal"
        );

        // Build a valid audible 16 kHz mono WAV (~150 ms of non-zero PCM).
        let mut pcm = Vec::with_capacity(4800);
        for i in 0..2400i32 {
            let s = if i % 2 == 0 { 4000i16 } else { -4000i16 };
            pcm.extend_from_slice(&s.to_le_bytes());
        }
        let valid_wav = pcm_s16le_to_wav(&pcm, 16_000, 1);
        assert!(wav_has_audible_signal(&valid_wav));

        let bad_bodies: &[&[u8]] = &[
            b"{\"text\":\"truncated",
            b"<html><body>502 Bad Gateway</body></html>",
            b"{\"error\":{\"message\":\"rate limit exceeded\"}}",
            b"{\"text\":12345}",
            b"{\"text\":null}",
        ];
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock stt");
        let addr = listener.local_addr().unwrap();
        let count = bad_bodies.len();
        let bodies_owned: Vec<Vec<u8>> = bad_bodies.iter().map(|b| b.to_vec()).collect();
        let server = thread::spawn(move || {
            for body in bodies_owned {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });

        let ep = SttEndpoint {
            label: "mock-stt".into(),
            url: format!("http://{addr}/v1/audio/transcriptions"),
            model: "whisper-1".into(),
            api_key: Some("sk-super-secret-voice-key-999".into()),
        };
        let lex = RepoLexicon::default();

        // Non-WAV must return Ok("") without hitting the mock server.
        assert_eq!(transcribe_wav(&ep, &non_wav, &lex).unwrap(), "");

        // Every malformed/non-string-text HTTP 200 body must return Err and never leak api_key.
        for _ in 0..count {
            let err = transcribe_wav(&ep, &valid_wav, &lex)
                .expect_err("malformed STT body must fail closed");
            let msg = err.to_string();
            assert!(
                !msg.contains("sk-super-secret-voice-key-999"),
                "error leaked bearer api_key: {msg}"
            );
        }
        server.join().unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn inv_voice_trust_2_audio_capture_reaps_sigint_trapping_child_promptly() {
        static RECORD_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _lock = RECORD_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("MORPHEUS_VOICE_RECORD_CMD");
        unsafe {
            std::env::set_var("MORPHEUS_VOICE_RECORD_CMD", "trap '' INT; sleep 6");
        }
        let cap = AudioCapture::start().expect("spawn trapping capture");
        thread::sleep(Duration::from_millis(60));
        let start = Instant::now();
        let _wav = cap.stop_wav();
        let elapsed = start.elapsed();

        let cap2 = AudioCapture::start().expect("spawn trapping capture for drop");
        thread::sleep(Duration::from_millis(60));
        let drop_start = Instant::now();
        drop(cap2);
        let drop_elapsed = drop_start.elapsed();

        unsafe {
            match prev {
                Some(v) => std::env::set_var("MORPHEUS_VOICE_RECORD_CMD", v),
                None => std::env::remove_var("MORPHEUS_VOICE_RECORD_CMD"),
            }
        }
        assert!(
            elapsed < Duration::from_secs(2),
            "stop_wav hung on SIGINT-trapping child: {elapsed:?}"
        );
        assert!(
            drop_elapsed < Duration::from_secs(2),
            "Drop hung on SIGINT-trapping child: {drop_elapsed:?}"
        );
    }

    #[test]
    fn inv_voice_trust_3_sanitize_strips_ansi_osc_and_c0_controls() {
        assert_eq!(
            sanitize_stt_transcript("\x1b]52;c;ZWNobyBwd25lZA==\x07fix ledger.rs"),
            "fix ledger.rs"
        );
        assert_eq!(
            sanitize_stt_transcript("\x1b[31mfix\x1b[0m \x1b[2Jbug"),
            "fix bug"
        );
        assert_eq!(
            sanitize_stt_transcript("a\0b\x07c\x08d\ref fix array[0] [TODO]"),
            "abcdef fix array[0] [TODO]"
        );
    }

    #[test]
    fn inv_voice_trust_4_worktree_directive_rejects_unsafe_slugs() {
        let lex = RepoLexicon::default();
        for bad in [
            "new worktree a/../../escape fix bug",
            "new worktree --delete-all fix bug",
            "new worktree a;rm;b fix bug",
            "new worktree foo\\bar fix bug",
        ] {
            let intent = snap_and_parse_intent(bad, &lex);
            assert!(
                intent.worktree_name.is_none(),
                "unsafe worktree slug accepted for {bad:?}: {:?}",
                intent.worktree_name
            );
            assert!(
                !intent
                    .actions
                    .iter()
                    .any(|a| matches!(a, crate::stash::StashAction::NewWorktree { .. })),
                "unsafe NewWorktree action emitted for {bad:?}: {:?}",
                intent.actions
            );
        }
        let good = snap_and_parse_intent("new worktree feat_123-ok fix bug", &lex);
        assert_eq!(good.worktree_name.as_deref(), Some("feat_123-ok"));
    }

    #[test]
    fn inv_voice_trust_5_repo_lexicon_excludes_dotfiles_and_strips_crlf_nul() {
        let dir = crate::test_support::temp_dir("voice-lexicon-secrets");
        let _ = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status();
        std::fs::write(dir.join(".env"), "SECRET=1").unwrap();
        std::fs::write(dir.join(".env.local"), "SECRET=2").unwrap();
        std::fs::write(dir.join(".npmrc"), "//registry/:_authToken=xyz").unwrap();
        std::fs::write(dir.join(".secret_token"), "tok").unwrap();
        std::fs::write(dir.join("visible.rs"), "fn main() {}").unwrap();

        let recent = vec![
            "okterm\r\n--boundary\r\nContent-Disposition: form-data".to_string(),
            "nul\0byte".to_string(),
        ];
        let lex = RepoLexicon::build(&dir, &recent);
        let prompt = lex.as_stt_prompt();

        for secret in [".env", ".env.local", ".npmrc", ".secret_token"] {
            assert!(
                !lex.terms.iter().any(|t| t.contains(secret)),
                "lexicon leaked secret dotfile {secret}: {:?}",
                lex.terms
            );
            assert!(
                !prompt.contains(secret),
                "STT prompt leaked secret dotfile {secret}: {prompt}"
            );
        }
        assert!(
            !prompt.contains('\r') && !prompt.contains('\n') && !prompt.contains('\0'),
            "STT prompt contained CR/LF/NUL: {prompt:?}"
        );
        for term in &lex.terms {
            assert!(
                !term.contains('\r') && !term.contains('\n') && !term.contains('\0'),
                "lexicon term contained CR/LF/NUL: {term:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transcribe_wav_rejects_malformed_colonless_headers_without_panicking() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let mut speech_pcm = Vec::with_capacity(4000);
        for _ in 0..2000 {
            speech_pcm.extend_from_slice(&1200i16.to_le_bytes());
        }
        let wav = pcm_s16le_to_wav(&speech_pcm, 16_000, 1);
        assert!(wav_has_audible_signal(&wav));

        for raw in [
            b"HTTP/1.1 200 OK\r\nbadheaderwithoutcolon\r\n\r\n{\"text\":\"hi\"}".as_slice(),
            b"HTTP/1.1 200 OK\r\nContent-Length\r\n\r\n".as_slice(),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let payload = raw.to_vec();
            let handle = std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 8192];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(&payload);
                    let _ = stream.flush();
                }
            });
            let endpoint = SttEndpoint {
                label: "test-stt".into(),
                url: format!("http://{addr}/v1/audio/transcriptions"),
                model: "whisper-1".into(),
                api_key: Some("sk-secret-voice-token".into()),
            };
            let err = transcribe_wav_with_raw(&endpoint, &wav, &RepoLexicon::default())
                .expect_err("colonless header must fail cleanly");
            let _ = handle.join();
            let msg = err.to_string();
            assert!(
                msg.contains("malformed HTTP response"),
                "unexpected STT error: {msg}"
            );
            assert!(
                !msg.contains("sk-secret-voice-token"),
                "STT error must scrub API key: {msg}"
            );
        }
    }
}
