//! Codebase-aware voice capture, STT adapter, and deterministic code-snapping.
//!
//! Designed strictly under the Lightspeed Doctrine:
//! - Zero audio init, zero threads, and zero RSS cost until triggered.
//! - Zero C audio library bindings or bundled ML weights in the default binary.
//! - Audio capture uses OS-native PCM pipes (`pw-record`, `parec`, `arecord`,
//!   `rec`, or `ffmpeg`) with stderr suppressed so TUI output is never corrupted.
//! - Live audio metrics (RMS + 3 frequency bands) are published via a single
//!   lock-free `AtomicU64` so the 60 fps 4D Pentachoron never blocks.
//! - Free-first, one-process-first STT: in-process pure-Rust `tinyasr`
//!   (`TelegramMessenger/TinyASR`) is the default local backend ($0 offline,
//!   zero daemon, zero child processes), with local `whisper-server`, Groq
//!   free tier (`whisper-large-v3-turbo`), OpenAI BYOK (`gpt-4o-transcribe`),
//!   and `MORPHEUS_STT_URL` as clean fallbacks.

use crate::error::{Result, RuntimeError};
use crate::secrets::SecretStore;
use crate::stash::{StashAction, StashTargetMode};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

    // 2. Spoken slash command at the start ("slash diff", "Slash diff.", "Slash undo...",
    //    "Slash swap codex.", "Slash worktree auth-fix!").
    let lower = text.to_ascii_lowercase();
    for cmd in [
        "worktree", "diff", "undo", "naked", "plan", "stash", "skills", "resume", "models", "swap",
        "status", "verify", "help",
    ] {
        let prefix = format!("slash {cmd}");
        if let Some(after_prefix) = lower.strip_prefix(&prefix) {
            let boundary_ok = after_prefix.is_empty()
                || after_prefix.starts_with(char::is_whitespace)
                || after_prefix
                    .trim_start_matches(['.', '?', '!', ','])
                    .is_empty()
                || (after_prefix.starts_with(',')
                    && after_prefix[1..].starts_with(char::is_whitespace));
            if boundary_ok {
                let rest = text[prefix.len()..]
                    .trim_start_matches(|c: char| {
                        c.is_whitespace() || matches!(c, '.' | '?' | '!' | ',')
                    })
                    .trim_end_matches(|c: char| {
                        c.is_whitespace() || matches!(c, '.' | '?' | '!' | ',')
                    });
                text = if rest.is_empty() {
                    format!("/{cmd}")
                } else {
                    format!("/{cmd} {rest}")
                };
                break;
            }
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
            let ext_raw = tokens[i + 2].trim_end_matches([',', '.', ';', '?', '!']);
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

/// Configuration for an STT backend (in-process `tinyasr` or OpenAI-compatible HTTP).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SttEndpoint {
    pub label: String,
    pub url: String,
    pub model: String,
    pub api_key: Option<String>,
}

/// Default HuggingFace `TelegramMessenger/TinyASR` English model pack.
pub const DEFAULT_TINYASR_PACK: &str = "en-es-it-pt";
/// Required Silero VAD ONNX file name used by `tinyasr`.
pub const TINYASR_SILERO_VAD_FILE: &str = "silero_vad.onnx";
/// Endpoint label for the in-process pure-Rust TinyASR backend.
pub const TINYASR_ENDPOINT_LABEL: &str = "local-tinyasr";
/// Sentinel URL for the in-process pure-Rust TinyASR backend.
pub const TINYASR_ENDPOINT_URL: &str = "in-process://tinyasr";

const TINYASR_HF_MODELS_BASE_URL: &str =
    "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models";
const MAX_TINYASR_DOWNLOAD_BYTES: u64 = 128 * 1024 * 1024;
const MAX_TINYASR_DECOMPRESSED_ASR_BYTES: u64 = 256 * 1024 * 1024;
const MAX_TINYASR_DECOMPRESSED_VAD_BYTES: u64 = 32 * 1024 * 1024;

const TINYASR_STATE_IDLE: u8 = 0;
const TINYASR_STATE_DOWNLOADING: u8 = 1;
const TINYASR_STATE_LOADING: u8 = 2;
const TINYASR_STATE_READY: u8 = 3;

const TINYASR_MAX_REDIRECTS: usize = 5;
const TINYASR_LEAD_SILENCE_SAMPLES: usize = 3_200; // ~200 ms at 16 kHz
const TINYASR_TRAIL_SILENCE_SAMPLES: usize = 8_000; // ~500 ms at 16 kHz
const TINYASR_SHORT_CLIP_MAX_SAMPLES: usize = 32_000; // 2.0 s at 16 kHz

static TINYASR_LOAD_STATE: AtomicU8 = AtomicU8::new(TINYASR_STATE_IDLE);

struct LoadStateGuard {
    armed: bool,
}

impl LoadStateGuard {
    fn enter(state: u8) -> Self {
        TINYASR_LOAD_STATE.store(state, Ordering::Release);
        Self { armed: true }
    }

    fn finish_ready(mut self) {
        TINYASR_LOAD_STATE.store(TINYASR_STATE_READY, Ordering::Release);
        self.armed = false;
    }
}

impl Drop for LoadStateGuard {
    fn drop(&mut self) {
        if self.armed {
            TINYASR_LOAD_STATE.store(TINYASR_STATE_IDLE, Ordering::Release);
        }
    }
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileFingerprint {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
}

impl FileFingerprint {
    fn capture(path: &Path) -> Result<Self> {
        let meta = std::fs::metadata(path).map_err(|e| {
            RuntimeError::Adapter(format!("stat TinyASR file {}: {e}", path.display()))
        })?;
        Ok(Self {
            path: path.to_path_buf(),
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }

    fn matches_disk(&self) -> bool {
        let Ok(meta) = std::fs::metadata(&self.path) else {
            return false;
        };
        meta.len() == self.len && meta.modified().ok() == self.modified
    }
}

struct CachedTinyAsr {
    asr: FileFingerprint,
    vad: FileFingerprint,
    models: Arc<tinyasr::Models>,
}

impl CachedTinyAsr {
    fn matches_files(&self, asr: &FileFingerprint, vad: &FileFingerprint) -> bool {
        &self.asr == asr && &self.vad == vad
    }

    fn matches_disk(&self) -> bool {
        self.asr.matches_disk() && self.vad.matches_disk()
    }
}

static TINYASR_CACHE: OnceLock<Mutex<Option<CachedTinyAsr>>> = OnceLock::new();
static TINYASR_INIT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Discovered local TinyASR model files (`asr` `.tzf`/`.tzf.gz` and Silero VAD `.onnx`/`.onnx.gz`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalTinyAsrFiles {
    pub asr: PathBuf,
    pub vad: PathBuf,
}

/// Optional UI status hint while TinyASR is downloading or loading on first use.
pub fn tinyasr_status_hint() -> Option<&'static str> {
    match TINYASR_LOAD_STATE.load(Ordering::Acquire) {
        TINYASR_STATE_DOWNLOADING => Some("downloading tinyasr model..."),
        TINYASR_STATE_LOADING => Some("loading tinyasr model..."),
        _ => None,
    }
}

fn tinyasr_is_cached() -> bool {
    TINYASR_CACHE.get().is_some_and(|m| {
        let guard = m.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().is_some_and(CachedTinyAsr::matches_disk)
    })
}

fn stt_backend_prefers_whisper() -> bool {
    std::env::var("MORPHEUS_STT_BACKEND")
        .ok()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("whisper"))
}

fn tinyasr_downloads_allowed_with_env(allow_in_test: bool, no_download_val: Option<&str>) -> bool {
    if !allow_in_test {
        return false;
    }
    match no_download_val {
        Some(val) => !matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        None => true,
    }
}

fn tinyasr_downloads_allowed() -> bool {
    let no_download = std::env::var("MORPHEUS_TINYASR_NO_DOWNLOAD").ok();
    tinyasr_downloads_allowed_with_env(!cfg!(test), no_download.as_deref())
}

fn strip_ascii_suffix_ignore_case<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    if !suffix.is_ascii() {
        return None;
    }
    let s_bytes = s.as_bytes();
    let suffix_bytes = suffix.as_bytes();
    if s_bytes.len() < suffix_bytes.len() {
        return None;
    }
    let split = s_bytes.len() - suffix_bytes.len();
    if s_bytes[split..].eq_ignore_ascii_case(suffix_bytes) {
        Some(&s[..split])
    } else {
        None
    }
}

fn strip_tinyasr_extension(name: &str) -> Option<&str> {
    strip_ascii_suffix_ignore_case(name, ".tzf.gz")
        .or_else(|| strip_ascii_suffix_ignore_case(name, ".tzf"))
}

fn validate_tinyasr_pack_stem(stem: &str) -> Option<String> {
    if stem.is_empty()
        || stem.len() > 64
        || stem.starts_with('-')
        || stem.starts_with('.')
        || stem.ends_with('.')
        || stem.contains("..")
        || !stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return None;
    }
    Some(stem.to_string())
}

fn sanitize_tinyasr_pack(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let stem = strip_tinyasr_extension(trimmed).unwrap_or(trimmed);
    validate_tinyasr_pack_stem(stem)
}

fn tinyasr_pack_name_from_path(asr_path: &Path) -> Option<String> {
    let name = asr_path.file_name()?.to_str()?;
    let stem = strip_tinyasr_extension(name)?;
    validate_tinyasr_pack_stem(stem)
}

fn active_tinyasr_pack() -> String {
    std::env::var("MORPHEUS_TINYASR_PACK")
        .ok()
        .and_then(|v| sanitize_tinyasr_pack(&v))
        .unwrap_or_else(|| DEFAULT_TINYASR_PACK.to_string())
}

fn tinyasr_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(xdg_data) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(xdg_data).join("morpheus/tinyasr"));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let home = PathBuf::from(home);
        let local_share = home.join(".local/share/morpheus/tinyasr");
        if !dirs.contains(&local_share) {
            dirs.push(local_share);
        }
        let cache_dir = home.join(".cache/morpheus/tinyasr");
        if !dirs.contains(&cache_dir) {
            dirs.push(cache_dir);
        }
    }
    dirs
}

fn default_tinyasr_install_dir() -> Result<PathBuf> {
    if let Some(xdg_data) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(xdg_data).join("morpheus/tinyasr"));
    }
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            RuntimeError::Adapter(
                "cannot resolve TinyASR cache directory: HOME and XDG_DATA_HOME are unset".into(),
            )
        })?;
    Ok(home.join(".local/share/morpheus/tinyasr"))
}

fn find_vad_in_dirs(dirs: &[PathBuf]) -> Option<PathBuf> {
    for dir in dirs {
        for name in ["silero_vad.onnx", "silero_vad.onnx.gz"] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn find_asr_in_dirs(dirs: &[PathBuf], preferred_pack: &str, strict_pack: bool) -> Option<PathBuf> {
    // 1. Fast O(1) exact lowercase stat check across all search directories (preferring uncompressed .tzf).
    for dir in dirs {
        for ext in [".tzf", ".tzf.gz"] {
            let candidate = dir.join(format!("{preferred_pack}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    // 2. Scan directory entries using canonical pack names (`tinyasr_pack_name_from_path`).
    //    Entries whose filename cannot produce a valid pack stem are ignored so malformed
    //    filenames cannot outrank valid packs or poison `resolve_stt_endpoint()`.
    //    When `strict_pack == true`, only entries matching `preferred_pack` qualify (e.g.
    //    uppercase extensions like `en-ru-uk.TZF.GZ`).
    let mut found = Vec::new();
    for (dir_idx, dir) in dirs.iter().enumerate() {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(pack_name) = tinyasr_pack_name_from_path(&path) else {
                continue;
            };
            if strict_pack && pack_name != preferred_pack {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let compressed_rank =
                usize::from(strip_ascii_suffix_ignore_case(name, ".tzf.gz").is_some());
            let rank = if pack_name == preferred_pack {
                0
            } else if pack_name == DEFAULT_TINYASR_PACK {
                1
            } else if pack_name.eq_ignore_ascii_case("en")
                || pack_name
                    .as_bytes()
                    .get(..3)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"en-"))
            {
                2
            } else {
                3
            };
            found.push((rank, compressed_rank, dir_idx, path));
        }
    }
    found.sort_by(|a, b| (a.0, a.1, a.2, &a.3).cmp(&(b.0, b.1, b.2, &b.3)));
    found.into_iter().next().map(|(_, _, _, p)| p)
}

fn discover_local_tinyasr_models_for_pack(
    pack_override: Option<&str>,
) -> Option<LocalTinyAsrFiles> {
    let mut dirs = tinyasr_search_dirs();
    let override_exact = pack_override.and_then(|raw| validate_tinyasr_pack_stem(raw.trim()));
    let override_sanitized = pack_override.and_then(sanitize_tinyasr_pack);
    let env_pack = std::env::var("MORPHEUS_TINYASR_PACK")
        .ok()
        .and_then(|v| sanitize_tinyasr_pack(&v));
    let explicit_pack = override_sanitized.as_deref().or(env_pack.as_deref());
    let pack = explicit_pack.unwrap_or(DEFAULT_TINYASR_PACK);

    let asr = if let Some(explicit) =
        std::env::var_os("MORPHEUS_TINYASR_MODEL").filter(|v| !v.is_empty())
    {
        let p = PathBuf::from(explicit);
        if !p.is_file() {
            return None;
        }
        if let Some(parent) = p.parent() {
            let parent_buf = parent.to_path_buf();
            if !dirs.contains(&parent_buf) {
                dirs.insert(0, parent_buf);
            }
        }
        p
    } else if let Some(exact) = override_exact
        .as_deref()
        .filter(|exact| Some(*exact) != override_sanitized.as_deref())
    {
        find_asr_in_dirs(&dirs, exact, true)
            .or_else(|| find_asr_in_dirs(&dirs, pack, explicit_pack.is_some()))?
    } else {
        find_asr_in_dirs(&dirs, pack, explicit_pack.is_some())?
    };

    let vad = find_vad_in_dirs(&dirs)?;
    Some(LocalTinyAsrFiles { asr, vad })
}

/// Discover local TinyASR ASR + Silero VAD files on disk without performing any
/// network I/O.
pub fn discover_local_tinyasr_models() -> Option<LocalTinyAsrFiles> {
    discover_local_tinyasr_models_for_pack(None)
}

fn resolve_redirect_location(
    current_url: &str,
    location: &str,
    require_https: bool,
) -> Result<String> {
    let loc = location.trim();
    if loc.is_empty() {
        return Err(RuntimeError::Adapter(format!(
            "download TinyASR asset {current_url} failed: empty redirect Location header"
        )));
    }
    let resolved = if loc.starts_with("https://") {
        loc.to_string()
    } else if loc.starts_with("http://") {
        if require_https {
            return Err(RuntimeError::Adapter(format!(
                "refusing insecure HTTP redirect for TinyASR asset: {loc}"
            )));
        }
        loc.to_string()
    } else if loc.starts_with("//") {
        let scheme = if current_url.starts_with("https://") {
            "https:"
        } else if !require_https && current_url.starts_with("http://") {
            "http:"
        } else {
            return Err(RuntimeError::Adapter(format!(
                "refusing insecure redirect scheme for TinyASR asset: {loc}"
            )));
        };
        format!("{scheme}{loc}")
    } else if loc.starts_with('/') {
        let scheme_end = current_url.find("://").ok_or_else(|| {
            RuntimeError::Adapter(format!("invalid TinyASR download URL: {current_url}"))
        })?;
        let authority_start = scheme_end + 3;
        let authority_end = current_url[authority_start..]
            .find('/')
            .map(|idx| authority_start + idx)
            .unwrap_or(current_url.len());
        let origin = &current_url[..authority_end];
        if require_https && !origin.starts_with("https://") {
            return Err(RuntimeError::Adapter(format!(
                "refusing non-HTTPS TinyASR download origin: {origin}"
            )));
        }
        format!("{origin}{loc}")
    } else {
        return Err(RuntimeError::Adapter(format!(
            "unsupported TinyASR redirect target: {loc}"
        )));
    };

    if require_https && !resolved.starts_with("https://") {
        return Err(RuntimeError::Adapter(format!(
            "refusing non-HTTPS TinyASR redirect target: {resolved}"
        )));
    }
    Ok(resolved)
}

fn download_file_atomic(url: &str, dest: &Path, max_bytes: u64, expect_gzip: bool) -> Result<()> {
    download_file_atomic_with_policy(url, dest, max_bytes, expect_gzip, true)
}

fn download_file_atomic_with_policy(
    url: &str,
    dest: &Path,
    max_bytes: u64,
    expect_gzip: bool,
    require_https: bool,
) -> Result<()> {
    if require_https && !url.starts_with("https://") {
        return Err(RuntimeError::Adapter(format!(
            "refusing non-HTTPS TinyASR download URL: {url}"
        )));
    }
    let parent = dest.parent().ok_or_else(|| {
        RuntimeError::Adapter(format!("invalid download destination: {}", dest.display()))
    })?;
    std::fs::create_dir_all(parent).map_err(|e| {
        RuntimeError::Adapter(format!("create TinyASR dir {}: {e}", parent.display()))
    })?;

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("model");
    let tmp_path = parent.join(format!(".{file_name}.{}.{nonce}.tmp", std::process::id()));
    let mut tmp_guard = TempFileGuard::new(tmp_path.clone());

    let agent: ureq::Agent = crate::http::hardened_agent_config()
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_per_read(Some(Duration::from_secs(30)))
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .into();

    let mut current_url = url.to_string();
    let resp = {
        let mut final_resp = None;
        for hop in 0..=TINYASR_MAX_REDIRECTS {
            let req = agent.get(&current_url).header(
                "User-Agent",
                &format!("morpheus/{}", env!("CARGO_PKG_VERSION")),
            );
            let resp = match crate::http::call_ureq(req) {
                Ok(resp) => resp,
                Err(crate::http::SafeUreqError::Status(code, _)) => {
                    return Err(RuntimeError::Adapter(format!(
                        "download TinyASR asset {current_url} failed: HTTP {code}"
                    )));
                }
                Err(crate::http::SafeUreqError::Transport(e)) => {
                    return Err(RuntimeError::Adapter(format!(
                        "download TinyASR asset {current_url} failed: {e}"
                    )));
                }
                Err(crate::http::SafeUreqError::MalformedResponse(reason)) => {
                    return Err(RuntimeError::Adapter(format!(
                        "download TinyASR asset {current_url} failed: {reason}"
                    )));
                }
            };
            let status = resp.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hop == TINYASR_MAX_REDIRECTS {
                    return Err(RuntimeError::Adapter(format!(
                        "download TinyASR asset {url} failed: too many redirects (>{TINYASR_MAX_REDIRECTS})"
                    )));
                }
                let loc = crate::http::response_header(&resp, "location").ok_or_else(|| {
                    RuntimeError::Adapter(format!(
                        "download TinyASR asset {current_url} failed: HTTP {status} missing Location header"
                    ))
                })?;
                current_url = resolve_redirect_location(&current_url, loc, require_https)?;
                continue;
            }
            if !(200..300).contains(&status) {
                return Err(RuntimeError::Adapter(format!(
                    "download TinyASR asset {current_url} failed: HTTP {status}"
                )));
            }
            final_resp = Some(resp);
            break;
        }
        final_resp.ok_or_else(|| {
            RuntimeError::Adapter(format!(
                "download TinyASR asset {url} failed: redirect loop terminated without response"
            ))
        })?
    };

    let mut reader = resp
        .into_body()
        .into_reader()
        .take(max_bytes.saturating_add(1));
    let mut file = std::fs::File::create(&tmp_path).map_err(|e| {
        RuntimeError::Adapter(format!("create temp file {}: {e}", tmp_path.display()))
    })?;
    let mut buf = [0u8; 32 * 1024];
    let mut total: u64 = 0;
    let mut magic = [0u8; 2];
    let mut magic_len = 0usize;

    loop {
        let n = reader.read(&mut buf).map_err(|e| {
            RuntimeError::Adapter(format!("read TinyASR asset {current_url} failed: {e}"))
        })?;
        if n == 0 {
            break;
        }
        if magic_len < 2 {
            let take = (2 - magic_len).min(n);
            magic[magic_len..magic_len + take].copy_from_slice(&buf[..take]);
            magic_len += take;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return Err(RuntimeError::Adapter(format!(
                "TinyASR asset {current_url} exceeded size limit ({max_bytes} bytes)"
            )));
        }
        file.write_all(&buf[..n]).map_err(|e| {
            RuntimeError::Adapter(format!("write temp file {}: {e}", tmp_path.display()))
        })?;
    }
    if total == 0 {
        return Err(RuntimeError::Adapter(format!(
            "TinyASR asset {current_url} was empty"
        )));
    }
    if expect_gzip && (magic_len < 2 || magic != [0x1f, 0x8b]) {
        return Err(RuntimeError::Adapter(format!(
            "TinyASR asset {current_url} is not a valid gzip archive"
        )));
    }
    file.flush().map_err(|e| {
        RuntimeError::Adapter(format!("flush temp file {}: {e}", tmp_path.display()))
    })?;
    let _ = file.sync_all();
    drop(file);

    std::fs::rename(&tmp_path, dest).map_err(|e| {
        RuntimeError::Adapter(format!("finalize TinyASR asset {}: {e}", dest.display()))
    })?;
    tmp_guard.disarm();
    Ok(())
}

fn ensure_tinyasr_files(pack_override: Option<&str>) -> Result<LocalTinyAsrFiles> {
    if let Some(files) = discover_local_tinyasr_models_for_pack(pack_override) {
        return Ok(files);
    }
    if !tinyasr_downloads_allowed() {
        return Err(RuntimeError::Adapter(
            "no local TinyASR model found and downloads are disabled (MORPHEUS_TINYASR_NO_DOWNLOAD=1); place en-es-it-pt.tzf.gz and silero_vad.onnx.gz in ~/.local/share/morpheus/tinyasr/ or set MORPHEUS_TINYASR_MODEL".into(),
        ));
    }

    let pack = pack_override
        .and_then(sanitize_tinyasr_pack)
        .unwrap_or_else(active_tinyasr_pack);
    let install_dir = default_tinyasr_install_dir()?;
    let mut dirs = tinyasr_search_dirs();
    if !dirs.contains(&install_dir) {
        dirs.insert(0, install_dir.clone());
    }

    let _download_guard = LoadStateGuard::enter(TINYASR_STATE_DOWNLOADING);

    let asr = if let Some(explicit) =
        std::env::var_os("MORPHEUS_TINYASR_MODEL").filter(|v| !v.is_empty())
    {
        let p = PathBuf::from(explicit);
        if !p.is_file() {
            return Err(RuntimeError::Adapter(format!(
                "MORPHEUS_TINYASR_MODEL does not exist: {}",
                p.display()
            )));
        }
        if let Some(parent) = p.parent() {
            let parent_buf = parent.to_path_buf();
            if !dirs.contains(&parent_buf) {
                dirs.insert(0, parent_buf);
            }
        }
        p
    } else if let Some(existing) = find_asr_in_dirs(&dirs, &pack, true) {
        existing
    } else {
        let filename = format!("{pack}.tzf.gz");
        let dest = install_dir.join(&filename);
        let url = format!("{TINYASR_HF_MODELS_BASE_URL}/{filename}");
        download_file_atomic(&url, &dest, MAX_TINYASR_DOWNLOAD_BYTES, true)?;
        dest
    };

    let vad = if let Some(existing) = find_vad_in_dirs(&dirs) {
        existing
    } else {
        let filename = format!("{TINYASR_SILERO_VAD_FILE}.gz");
        let dest = install_dir.join(&filename);
        let url = format!("{TINYASR_HF_MODELS_BASE_URL}/{filename}");
        download_file_atomic(&url, &dest, MAX_TINYASR_DOWNLOAD_BYTES, true)?;
        dest
    };

    Ok(LocalTinyAsrFiles { asr, vad })
}

fn read_maybe_gzip_bounded(path: &Path, max_decompressed: u64) -> Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)
        .map_err(|e| RuntimeError::Adapter(format!("open TinyASR file {}: {e}", path.display())))?;
    let mut magic = [0u8; 2];
    let mut magic_len = 0usize;
    while magic_len < 2 {
        let n = file.read(&mut magic[magic_len..]).map_err(|e| {
            RuntimeError::Adapter(format!("read TinyASR file {}: {e}", path.display()))
        })?;
        if n == 0 {
            break;
        }
        magic_len += n;
    }
    let is_gzip = magic_len == 2 && magic == [0x1f, 0x8b];
    if !is_gzip {
        if let Ok(meta) = file.metadata() {
            if meta.len() > max_decompressed {
                return Err(RuntimeError::Adapter(format!(
                    "TinyASR file {} exceeds size limit ({max_decompressed} bytes)",
                    path.display()
                )));
            }
        }
        let mut out = Vec::new();
        out.extend_from_slice(&magic[..magic_len]);
        let remaining_limit = max_decompressed
            .saturating_sub(magic_len as u64)
            .saturating_add(1);
        file.take(remaining_limit)
            .read_to_end(&mut out)
            .map_err(|e| {
                RuntimeError::Adapter(format!("read TinyASR file {}: {e}", path.display()))
            })?;
        if out.len() as u64 > max_decompressed {
            return Err(RuntimeError::Adapter(format!(
                "TinyASR file {} exceeds size limit ({max_decompressed} bytes)",
                path.display()
            )));
        }
        return Ok(out);
    }

    let max_compressed = max_decompressed
        .saturating_add(max_decompressed / 10)
        .saturating_add(64 * 1024);
    if let Ok(meta) = file.metadata() {
        if meta.len() > max_compressed {
            return Err(RuntimeError::Adapter(format!(
                "TinyASR file {} exceeds compressed size limit ({max_compressed} bytes)",
                path.display()
            )));
        }
    }
    let chained = std::io::Cursor::new(magic).chain(file.take(max_compressed));
    let mut decoder = GzDecoder::new(chained).take(max_decompressed.saturating_add(1));
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).map_err(|e| {
        RuntimeError::Adapter(format!("decompress TinyASR file {}: {e}", path.display()))
    })?;
    if out.len() as u64 > max_decompressed {
        return Err(RuntimeError::Adapter(format!(
            "decompressed TinyASR file {} exceeds size limit ({max_decompressed} bytes)",
            path.display()
        )));
    }
    Ok(out)
}

fn ensure_tinyasr_loaded(pack_override: Option<&str>) -> Result<Arc<tinyasr::Models>> {
    let _init_guard = TINYASR_INIT_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let files = ensure_tinyasr_files(pack_override)?;
    let asr_fp = FileFingerprint::capture(&files.asr)?;
    let vad_fp = FileFingerprint::capture(&files.vad)?;

    let cache = TINYASR_CACHE.get_or_init(|| Mutex::new(None));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref cached) = *guard {
            if cached.matches_files(&asr_fp, &vad_fp) {
                TINYASR_LOAD_STATE.store(TINYASR_STATE_READY, Ordering::Release);
                return Ok(Arc::clone(&cached.models));
            }
        }
    }

    let load_guard = LoadStateGuard::enter(TINYASR_STATE_LOADING);
    let asr_bytes = read_maybe_gzip_bounded(&files.asr, MAX_TINYASR_DECOMPRESSED_ASR_BYTES)?;
    let vad_bytes = read_maybe_gzip_bounded(&files.vad, MAX_TINYASR_DECOMPRESSED_VAD_BYTES)?;
    let mut models = tinyasr::Models::load(tinyasr::Files {
        asr: &asr_bytes,
        vad: &vad_bytes,
    })
    .map_err(|e| RuntimeError::Adapter(format!("load TinyASR models failed: {e}")))?;
    let threads = thread::available_parallelism()
        .map(|n| n.get().clamp(1, 4))
        .unwrap_or(2);
    models.set_threads(threads);
    let models = Arc::new(models);

    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(CachedTinyAsr {
            asr: asr_fp,
            vad: vad_fp,
            models: Arc::clone(&models),
        });
    }
    load_guard.finish_ready();
    Ok(models)
}

/// Decode a 16-bit PCM RIFF/WAVE buffer into mono `f32` samples in `[-1.0, 1.0]`.
pub fn wav_s16le_to_f32(wav_bytes: &[u8]) -> Result<Vec<f32>> {
    if !is_valid_wav_header(wav_bytes) {
        return Err(RuntimeError::Adapter("invalid RIFF/WAVE header".into()));
    }
    let mut offset = 12usize;
    let mut channels: u16 = 0;
    let mut sample_rate: u32 = 0;
    let mut bits_per_sample: u16 = 0;
    let mut saw_fmt = false;
    let mut data_slice: Option<&[u8]> = None;

    while let Some(payload_start) = offset.checked_add(8) {
        if payload_start > wav_bytes.len() {
            break;
        }
        let chunk_id = &wav_bytes[offset..offset + 4];
        let chunk_len = usize::try_from(u32::from_le_bytes([
            wav_bytes[offset + 4],
            wav_bytes[offset + 5],
            wav_bytes[offset + 6],
            wav_bytes[offset + 7],
        ]))
        .map_err(|_| RuntimeError::Adapter("WAV chunk length overflows usize".into()))?;
        let payload_end = payload_start
            .checked_add(chunk_len)
            .ok_or_else(|| RuntimeError::Adapter("WAV chunk length overflow".into()))?
            .min(wav_bytes.len());
        let payload = &wav_bytes[payload_start..payload_end];

        if chunk_id == b"fmt " {
            if chunk_len < 16 || payload.len() < 16 {
                return Err(RuntimeError::Adapter(
                    "truncated WAV fmt chunk (expected at least 16 bytes)".into(),
                ));
            }
            let audio_format = u16::from_le_bytes([payload[0], payload[1]]);
            if audio_format != 1 {
                return Err(RuntimeError::Adapter(format!(
                    "unsupported WAV audio format {audio_format} (expected PCM = 1)"
                )));
            }
            channels = u16::from_le_bytes([payload[2], payload[3]]);
            if channels == 0 {
                return Err(RuntimeError::Adapter(
                    "invalid WAV channel count 0 (expected >= 1)".into(),
                ));
            }
            sample_rate = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
            bits_per_sample = u16::from_le_bytes([payload[14], payload[15]]);
            saw_fmt = true;
        } else if chunk_id == b"data" {
            data_slice = Some(payload);
        }

        if saw_fmt && data_slice.is_some() {
            break;
        }

        // RIFF chunks are word-aligned (padded by 1 byte when odd).
        let padded = chunk_len
            .checked_add(chunk_len & 1)
            .ok_or_else(|| RuntimeError::Adapter("WAV chunk padding overflow".into()))?;
        offset = payload_start
            .checked_add(padded)
            .ok_or_else(|| RuntimeError::Adapter("WAV chunk offset overflow".into()))?;
    }

    if !saw_fmt {
        return Err(RuntimeError::Adapter(
            "WAV missing required fmt chunk".into(),
        ));
    }
    if bits_per_sample != 16 {
        return Err(RuntimeError::Adapter(format!(
            "unsupported WAV bit depth {bits_per_sample} (expected 16-bit s16le)"
        )));
    }
    if sample_rate != VOICE_SAMPLE_RATE {
        return Err(RuntimeError::Adapter(format!(
            "unsupported WAV sample rate {sample_rate} Hz (expected {VOICE_SAMPLE_RATE} Hz)"
        )));
    }

    let pcm = data_slice
        .ok_or_else(|| RuntimeError::Adapter("WAV missing required data chunk".into()))?;
    let ch = channels as usize;
    if ch == 1 {
        let pairs = pcm.as_chunks::<2>().0;
        let mut out = Vec::with_capacity(pairs.len());
        for pair in pairs {
            out.push(i16::from_le_bytes(*pair) as f32 / 32768.0);
        }
        Ok(out)
    } else {
        let frame_bytes = ch.saturating_mul(2);
        let frames = pcm.len() / frame_bytes;
        let mut out = Vec::with_capacity(frames);
        let inv_ch = 1.0 / (ch as f32);
        for frame in pcm.chunks_exact(frame_bytes) {
            let mut sum = 0.0f32;
            for pair in frame.as_chunks::<2>().0 {
                sum += i16::from_le_bytes(*pair) as f32 / 32768.0;
            }
            out.push(sum * inv_ch);
        }
        Ok(out)
    }
}

fn pad_tinyasr_samples(samples: &[f32]) -> Vec<f32> {
    let mut padded = Vec::with_capacity(
        TINYASR_LEAD_SILENCE_SAMPLES
            .saturating_add(samples.len())
            .saturating_add(TINYASR_TRAIL_SILENCE_SAMPLES),
    );
    padded.resize(TINYASR_LEAD_SILENCE_SAMPLES, 0.0);
    padded.extend_from_slice(samples);
    padded.resize(
        padded.len().saturating_add(TINYASR_TRAIL_SILENCE_SAMPLES),
        0.0,
    );
    padded
}

fn parse_tinyasr_langs(raw: Option<&str>) -> Vec<String> {
    let parsed: Vec<String> = raw
        .into_iter()
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if parsed.is_empty() {
        vec!["en".to_string()]
    } else {
        parsed
    }
}

fn append_tinyasr_words(raw: &mut String, words: &[tinyasr::Word]) {
    for word in words {
        let text = word.text.trim();
        if text.is_empty() {
            continue;
        }
        if !raw.is_empty() && !word.join {
            raw.push(' ');
        }
        raw.push_str(text);
    }
}

fn transcribe_with_tinyasr(endpoint: &SttEndpoint, wav_bytes: &[u8]) -> Result<(String, String)> {
    let samples = wav_s16le_to_f32(wav_bytes)?;
    if samples.is_empty() {
        return Ok((String::new(), String::new()));
    }
    let pack = if endpoint.model.is_empty() {
        None
    } else {
        Some(endpoint.model.as_str())
    };
    let models = ensure_tinyasr_loaded(pack)?;
    let lang_env = std::env::var("MORPHEUS_TINYASR_LANG").ok();
    let lang_owned = parse_tinyasr_langs(lang_env.as_deref());
    let langs: Vec<&str> = lang_owned.iter().map(String::as_str).collect();

    let padded = pad_tinyasr_samples(&samples);
    let mut raw = String::new();
    for piece in tinyasr::Transcription::new(&models, &padded, &langs, tinyasr::DEFAULT_BEAM) {
        append_tinyasr_words(&mut raw, &piece);
    }

    // Short utterances (<= 2.0 s) can occasionally miss Transcription's VAD
    // chunking; fall back cleanly to Session push+finish on the padded audio.
    if raw.trim().is_empty() && samples.len() <= TINYASR_SHORT_CLIP_MAX_SAMPLES {
        let mut session = tinyasr::Session::new(&models, &langs, tinyasr::Options::default());
        for ev in session.push(&padded).into_iter().chain(session.finish()) {
            match ev {
                tinyasr::Event::Commit(words) => append_tinyasr_words(&mut raw, &words),
                tinyasr::Event::Replace(words) => {
                    raw.clear();
                    append_tinyasr_words(&mut raw, &words);
                }
                _ => {}
            }
        }
    }

    Ok((sanitize_stt_transcript(&raw), raw.trim().to_string()))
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
/// so the local STT backend (in-process `tinyasr` by default, or `whisper-server`
/// when `MORPHEUS_STT_BACKEND=whisper`) loads its model *while* the user is speaking.
pub fn prewarm_local_stt() {
    if std::env::var_os("MORPHEUS_STT_URL").is_some() {
        return;
    }
    if stt_backend_prefers_whisper() {
        if whisper_server_reachable() {
            return;
        }
        let _ = thread::Builder::new()
            .name("morpheus-stt-prewarm".into())
            .spawn(|| {
                let _ = spawn_local_whisper_server();
            });
        return;
    }
    if tinyasr_is_cached() {
        return;
    }
    if discover_local_tinyasr_models().is_none() && !tinyasr_downloads_allowed() {
        return;
    }
    let _ = thread::Builder::new()
        .name("morpheus-stt-prewarm".into())
        .spawn(|| {
            let _ = ensure_tinyasr_loaded(None);
        });
}

fn resolve_tinyasr_endpoint_model(downloads_allowed: bool) -> Option<String> {
    let local_models = discover_local_tinyasr_models();
    let explicit_model_missing = std::env::var_os("MORPHEUS_TINYASR_MODEL")
        .filter(|v| !v.is_empty())
        .is_some_and(|p| !Path::new(&p).is_file());
    if local_models.is_none() && (explicit_model_missing || !downloads_allowed) {
        return None;
    }
    let explicit_pack = std::env::var("MORPHEUS_TINYASR_PACK")
        .ok()
        .and_then(|v| sanitize_tinyasr_pack(&v));
    let model = explicit_pack
        .or_else(|| {
            local_models
                .as_ref()
                .and_then(|files| tinyasr_pack_name_from_path(&files.asr))
        })
        .unwrap_or_else(active_tinyasr_pack);
    Some(model)
}

#[cfg(test)]
fn tinyasr_endpoint_available(downloads_allowed: bool) -> bool {
    resolve_tinyasr_endpoint_model(downloads_allowed).is_some()
}

/// Resolve the best available free-first, one-process-first STT endpoint:
/// 1. Explicit `MORPHEUS_STT_URL` env override.
/// 2. Local in-process `tinyasr` (`label: "local-tinyasr"`) unless
///    `MORPHEUS_STT_BACKEND=whisper` is set or TinyASR is unavailable offline.
/// 3. Local `whisper-server` at `http://127.0.0.1:8178/inference` (auto-spawned on demand if installed + model found).
/// 4. Groq free tier (`GROQ_API_KEY`) -> `whisper-large-v3-turbo`.
/// 5. OpenAI BYOK (`OPENAI_API_KEY`) -> `gpt-4o-transcribe`.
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

    if !stt_backend_prefers_whisper() {
        if let Some(model) = resolve_tinyasr_endpoint_model(tinyasr_downloads_allowed()) {
            return Ok(SttEndpoint {
                label: TINYASR_ENDPOINT_LABEL.into(),
                url: TINYASR_ENDPOINT_URL.into(),
                model,
                api_key: None,
            });
        }
    }

    // Fallback: local whisper-server if already listening or explicitly requested / available.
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
        "no STT backend configured: enable local TinyASR downloads (or place en-es-it-pt.tzf.gz + silero_vad.onnx.gz in ~/.local/share/morpheus/tinyasr/), start local `whisper-server --port 8178`, set GROQ_API_KEY (free tier), set OPENAI_API_KEY, or set MORPHEUS_STT_URL".into(),
    ))
}

/// Transcribe a WAV buffer via in-process `tinyasr` (`local-tinyasr`) or an
/// OpenAI-compatible `/v1/audio/transcriptions` (or local `whisper-server`
/// `/inference`) endpoint using `ureq`, returning `(sanitized_text, raw_text)`
/// for actionable diagnostics when no speech is found.
pub fn transcribe_wav_with_raw(
    endpoint: &SttEndpoint,
    wav_bytes: &[u8],
    lexicon: &RepoLexicon,
) -> Result<(String, String)> {
    if !wav_has_audible_signal(wav_bytes) {
        return Ok((String::new(), String::new()));
    }
    if endpoint.label == TINYASR_ENDPOINT_LABEL || endpoint.url == TINYASR_ENDPOINT_URL {
        return transcribe_with_tinyasr(endpoint, wav_bytes);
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

    struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl EnvGuard {
        fn capture(keys: &[&'static str]) -> Self {
            Self(keys.iter().map(|&k| (k, std::env::var_os(k))).collect())
        }

        fn set(&self, key: &str, val: impl AsRef<std::ffi::OsStr>) {
            unsafe {
                std::env::set_var(key, val);
            }
        }

        fn remove(&self, key: &str) {
            unsafe {
                std::env::remove_var(key);
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in &self.0 {
                unsafe {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
    }

    #[test]
    fn tinyasr_model_discovery_honors_env_xdg_home_and_pack_priority() {
        let _lock = crate::test_support::env_lock();
        let guard = EnvGuard::capture(&[
            "XDG_DATA_HOME",
            "HOME",
            "MORPHEUS_TINYASR_MODEL",
            "MORPHEUS_TINYASR_PACK",
        ]);
        let dir = crate::test_support::temp_dir("tinyasr-discovery");
        let xdg = dir.join("xdg");
        let home = dir.join("home");
        let xdg_tinyasr = xdg.join("morpheus/tinyasr");
        let home_tinyasr = home.join(".local/share/morpheus/tinyasr");
        std::fs::create_dir_all(&xdg_tinyasr).unwrap();
        std::fs::create_dir_all(&home_tinyasr).unwrap();

        guard.set("XDG_DATA_HOME", &xdg);
        guard.set("HOME", &home);
        guard.remove("MORPHEUS_TINYASR_MODEL");
        guard.remove("MORPHEUS_TINYASR_PACK");

        // Empty dirs -> None.
        assert!(discover_local_tinyasr_models().is_none());

        // ASR without Silero VAD -> None (both are required by tinyasr::Files).
        let asr_xdg = xdg_tinyasr.join("en-es-it-pt.tzf.gz");
        std::fs::write(&asr_xdg, b"dummy-asr").unwrap();
        assert!(discover_local_tinyasr_models().is_none());

        // Adding Silero VAD completes discovery.
        let vad_xdg = xdg_tinyasr.join("silero_vad.onnx.gz");
        std::fs::write(&vad_xdg, b"dummy-vad").unwrap();
        let found = discover_local_tinyasr_models().expect("discover xdg pair");
        assert_eq!(found.asr, asr_xdg);
        assert_eq!(found.vad, vad_xdg);

        // Explicit pack selects that pack strictly.
        guard.set("MORPHEUS_TINYASR_PACK", "en-ru-uk");
        assert!(discover_local_tinyasr_models().is_none());
        let ru_pack = home_tinyasr.join("en-ru-uk.tzf.gz");
        std::fs::write(&ru_pack, b"dummy-ru").unwrap();
        let found_ru = discover_local_tinyasr_models().expect("discover explicit pack");
        assert_eq!(found_ru.asr, ru_pack);
        assert_eq!(found_ru.vad, vad_xdg);

        // Path traversal pack names are rejected and fall back to default.
        assert_eq!(sanitize_tinyasr_pack("../etc/passwd"), None);
        assert_eq!(sanitize_tinyasr_pack("-bad"), None);
        assert_eq!(
            sanitize_tinyasr_pack("en-es-it-pt.tzf.gz").as_deref(),
            Some("en-es-it-pt")
        );

        // Explicit MORPHEUS_TINYASR_MODEL with sibling VAD overrides search dirs.
        let custom_dir = dir.join("custom");
        std::fs::create_dir_all(&custom_dir).unwrap();
        let custom_asr = custom_dir.join("my-model.tzf");
        let custom_vad = custom_dir.join("silero_vad.onnx");
        std::fs::write(&custom_asr, b"dummy-custom-asr").unwrap();
        std::fs::write(&custom_vad, b"dummy-custom-vad").unwrap();
        guard.set("MORPHEUS_TINYASR_MODEL", &custom_asr);
        let found_custom = discover_local_tinyasr_models().expect("discover explicit model");
        assert_eq!(found_custom.asr, custom_asr);
        assert_eq!(found_custom.vad, custom_vad);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_stt_endpoint_priority_and_whisper_fallback() {
        let _lock = crate::test_support::env_lock();
        let guard = EnvGuard::capture(&[
            "MORPHEUS_STT_URL",
            "MORPHEUS_STT_MODEL",
            "MORPHEUS_STT_API_KEY",
            "MORPHEUS_STT_BACKEND",
            "MORPHEUS_TINYASR_MODEL",
            "MORPHEUS_TINYASR_PACK",
            "MORPHEUS_TINYASR_NO_DOWNLOAD",
            "MORPHEUS_WHISPER_MODEL",
            "WHISPER_MODEL",
            "XDG_DATA_HOME",
            "HOME",
            "GROQ_API_KEY",
            "OPENAI_API_KEY",
        ]);
        let dir = crate::test_support::temp_dir("stt-resolve-priority");
        let xdg = dir.join("xdg");
        let home = dir.join("home");
        let tinyasr_dir = xdg.join("morpheus/tinyasr");
        std::fs::create_dir_all(&tinyasr_dir).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        guard.set("XDG_DATA_HOME", &xdg);
        guard.set("HOME", &home);
        guard.remove("MORPHEUS_STT_URL");
        guard.remove("MORPHEUS_STT_BACKEND");
        guard.remove("MORPHEUS_TINYASR_MODEL");
        guard.remove("MORPHEUS_TINYASR_PACK");
        guard.remove("MORPHEUS_WHISPER_MODEL");
        guard.remove("WHISPER_MODEL");
        guard.set("MORPHEUS_TINYASR_NO_DOWNLOAD", "1");
        guard.set("GROQ_API_KEY", "gsk_test_key");
        guard.set("OPENAI_API_KEY", "sk_test_key");

        // 1. Offline with no local TinyASR files -> falls through to Groq (unless whisper-server is already running).
        if !whisper_server_reachable() {
            let ep = resolve_stt_endpoint().expect("fallback to groq");
            assert_eq!(ep.label, "groq-whisper-turbo");
        }

        // 2. With local TinyASR model files present -> local-tinyasr wins over Groq/OpenAI.
        std::fs::write(tinyasr_dir.join("en-es-it-pt.tzf.gz"), b"dummy-asr").unwrap();
        std::fs::write(tinyasr_dir.join("silero_vad.onnx.gz"), b"dummy-vad").unwrap();
        let ep = resolve_stt_endpoint().expect("resolve local-tinyasr");
        assert_eq!(ep.label, TINYASR_ENDPOINT_LABEL);
        assert_eq!(ep.url, TINYASR_ENDPOINT_URL);
        assert_eq!(ep.model, DEFAULT_TINYASR_PACK);
        assert!(ep.api_key.is_none());

        // 3. Explicit MORPHEUS_STT_BACKEND=whisper bypasses local-tinyasr.
        guard.set("MORPHEUS_STT_BACKEND", "whisper");
        let ep_whisper = resolve_stt_endpoint().expect("whisper fallback");
        assert_ne!(ep_whisper.label, TINYASR_ENDPOINT_LABEL);
        if !whisper_server_reachable() {
            assert_eq!(ep_whisper.label, "groq-whisper-turbo");
        }

        // 4. Explicit MORPHEUS_STT_URL always wins (priority 1).
        guard.remove("MORPHEUS_STT_BACKEND");
        guard.set(
            "MORPHEUS_STT_URL",
            "http://127.0.0.1:9999/v1/audio/transcriptions",
        );
        let ep_custom = resolve_stt_endpoint().expect("custom url wins");
        assert_eq!(ep_custom.label, "custom-stt");
        assert_eq!(
            ep_custom.url,
            "http://127.0.0.1:9999/v1/audio/transcriptions"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wav_s16le_to_f32_decodes_mono_stereo_and_rejects_invalid_wav() {
        // Mono round-trip.
        let mut mono_pcm = Vec::new();
        for s in [0i16, 16_384, -16_384, 32_767, -32_768] {
            mono_pcm.extend_from_slice(&s.to_le_bytes());
        }
        let wav = pcm_s16le_to_wav(&mono_pcm, VOICE_SAMPLE_RATE, 1);
        let decoded = wav_s16le_to_f32(&wav).expect("decode mono wav");
        assert_eq!(decoded.len(), 5);
        assert!((decoded[0] - 0.0).abs() < 1e-6);
        assert!((decoded[1] - 0.5).abs() < 1e-5);
        assert!((decoded[2] + 0.5).abs() < 1e-5);
        assert!((decoded[4] + 1.0).abs() < 1e-6);

        // Stereo downmix averages L + R.
        let mut stereo_pcm = Vec::new();
        stereo_pcm.extend_from_slice(&16_384i16.to_le_bytes());
        stereo_pcm.extend_from_slice(&0i16.to_le_bytes());
        let stereo_wav = pcm_s16le_to_wav(&stereo_pcm, VOICE_SAMPLE_RATE, 2);
        let downmixed = wav_s16le_to_f32(&stereo_wav).expect("decode stereo wav");
        assert_eq!(downmixed.len(), 1);
        assert!((downmixed[0] - 0.25).abs() < 1e-5);

        // Invalid header and wrong sample rate fail closed.
        assert!(wav_s16le_to_f32(b"not-a-wav").is_err());
        let bad_rate = pcm_s16le_to_wav(&mono_pcm, 44_100, 1);
        assert!(wav_s16le_to_f32(&bad_rate).is_err());
    }

    #[test]
    fn transcribe_wav_tinyasr_handles_silence_offline_and_corrupt_files() {
        let _lock = crate::test_support::env_lock();
        let guard = EnvGuard::capture(&[
            "XDG_DATA_HOME",
            "HOME",
            "MORPHEUS_TINYASR_MODEL",
            "MORPHEUS_TINYASR_PACK",
            "MORPHEUS_TINYASR_NO_DOWNLOAD",
        ]);
        let dir = crate::test_support::temp_dir("tinyasr-errors");
        guard.set("XDG_DATA_HOME", dir.join("xdg"));
        guard.set("HOME", dir.join("home"));
        guard.remove("MORPHEUS_TINYASR_MODEL");
        guard.remove("MORPHEUS_TINYASR_PACK");
        guard.set("MORPHEUS_TINYASR_NO_DOWNLOAD", "1");

        let ep = SttEndpoint {
            label: TINYASR_ENDPOINT_LABEL.into(),
            url: TINYASR_ENDPOINT_URL.into(),
            model: DEFAULT_TINYASR_PACK.into(),
            api_key: None,
        };
        let lex = RepoLexicon::default();

        // Digital silence returns empty without loading any model.
        let silent_wav = pcm_s16le_to_wav(&vec![0u8; 6_400], VOICE_SAMPLE_RATE, 1);
        assert_eq!(
            transcribe_wav_with_raw(&ep, &silent_wav, &lex).unwrap(),
            (String::new(), String::new())
        );

        // Audible WAV with missing local models + NO_DOWNLOAD fails cleanly.
        let mut audible_pcm = Vec::with_capacity(6_400);
        for i in 0..3_200i32 {
            let s = if i % 2 == 0 { 4000i16 } else { -4000i16 };
            audible_pcm.extend_from_slice(&s.to_le_bytes());
        }
        let audible_wav = pcm_s16le_to_wav(&audible_pcm, VOICE_SAMPLE_RATE, 1);
        let err = transcribe_wav_with_raw(&ep, &audible_wav, &lex)
            .expect_err("missing offline TinyASR models must return Err");
        assert!(err.to_string().contains("no local TinyASR model found"));

        // Corrupt model files fail cleanly without panicking.
        let tinyasr_dir = dir.join("xdg/morpheus/tinyasr");
        std::fs::create_dir_all(&tinyasr_dir).unwrap();
        std::fs::write(tinyasr_dir.join("en-es-it-pt.tzf.gz"), b"\x1f\x8bcorrupt").unwrap();
        std::fs::write(tinyasr_dir.join("silero_vad.onnx.gz"), b"\x1f\x8bcorrupt").unwrap();
        let corrupt_err = transcribe_wav_with_raw(&ep, &audible_wav, &lex)
            .expect_err("corrupt gzip TinyASR model must fail cleanly");
        assert!(corrupt_err.to_string().contains("decompress TinyASR"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tinyasr_real_inference_when_local_pack_installed() {
        let _lock = crate::test_support::env_lock();
        let Some(files) = discover_local_tinyasr_models() else {
            return;
        };
        if std::fs::metadata(&files.asr).map(|m| m.len()).unwrap_or(0) < 1_000_000 {
            return;
        }
        let ep = SttEndpoint {
            label: TINYASR_ENDPOINT_LABEL.into(),
            url: TINYASR_ENDPOINT_URL.into(),
            model: DEFAULT_TINYASR_PACK.into(),
            api_key: None,
        };
        // 1 second of 440 Hz tone at 16 kHz (passes audible gate, exercises full TinyASR pipeline).
        let mut pcm = Vec::with_capacity(VOICE_SAMPLE_RATE as usize * 2);
        for i in 0..VOICE_SAMPLE_RATE {
            let t = i as f32 / VOICE_SAMPLE_RATE as f32;
            let sample = ((2.0 * std::f32::consts::PI * 440.0 * t).sin() * 8000.0) as i16;
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
        let wav = pcm_s16le_to_wav(&pcm, VOICE_SAMPLE_RATE, 1);
        let (clean, _raw) = transcribe_wav_with_raw(&ep, &wav, &RepoLexicon::default())
            .expect("real TinyASR inference should succeed");
        assert!(clean.len() < 1024);
    }

    #[test]
    fn download_file_atomic_follows_redirects_enforces_https_and_cleans_temp_files() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        // 1. HTTPS redirect policy rejects HTTP downgrades and allows HTTPS / relative redirects.
        assert!(
            resolve_redirect_location(
                "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models/en-es-it-pt.tzf.gz",
                "http://cdn.example.com/file.gz",
                true,
            )
            .is_err()
        );
        assert_eq!(
            resolve_redirect_location(
                "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models/en-es-it-pt.tzf.gz",
                "https://us.aws.cdn.hf.co/blobs/abc",
                true,
            )
            .unwrap(),
            "https://us.aws.cdn.hf.co/blobs/abc"
        );
        assert_eq!(
            resolve_redirect_location("https://huggingface.co/old/path", "/new/path", true,)
                .unwrap(),
            "https://huggingface.co/new/path"
        );

        let dir = crate::test_support::temp_dir("tinyasr-download-redirect");
        let dest = dir.join("en-es-it-pt.tzf.gz");

        // Reject non-HTTPS initial URL when require_https = true.
        assert!(
            download_file_atomic("http://127.0.0.1:1/model.tzf.gz", &dest, 1024, true).is_err()
        );

        // 2. Follow 302 redirect on loopback server and write destination atomically.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind redirect server");
        let addr = listener.local_addr().unwrap();
        let gzip_bytes: Vec<u8> = vec![0x1f, 0x8b, 0x08, 0x00, 0x01, 0x02, 0x03, 0x04];
        let payload_ok = gzip_bytes.clone();
        let server = thread::spawn(move || {
            // Hop 1: 302 redirect to /cdn/model.tzf.gz
            let (mut s1, _) = listener.accept().expect("accept hop 1");
            let mut buf = [0u8; 4096];
            let _ = s1.read(&mut buf);
            let _ = s1.write_all(
                b"HTTP/1.1 302 Found\r\nLocation: /cdn/model.tzf.gz\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            let _ = s1.flush();

            // Hop 2: 200 OK with gzip magic bytes
            let (mut s2, _) = listener.accept().expect("accept hop 2");
            let _ = s2.read(&mut buf);
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload_ok.len()
            );
            let _ = s2.write_all(hdr.as_bytes());
            let _ = s2.write_all(&payload_ok);
            let _ = s2.flush();

            // Hop 3: 200 OK with invalid (non-gzip) payload to test TempFileGuard cleanup
            let (mut s3, _) = listener.accept().expect("accept hop 3");
            let _ = s3.read(&mut buf);
            let _ = s3.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nnot-a-gzip",
            );
            let _ = s3.flush();
        });

        let url = format!("http://{addr}/resolve/main/models/en-es-it-pt.tzf.gz");
        download_file_atomic_with_policy(&url, &dest, 1024, true, false)
            .expect("302 redirect download should succeed");
        assert_eq!(std::fs::read(&dest).unwrap(), gzip_bytes);

        // 3. Invalid gzip download fails and leaves zero leftover .tmp files.
        let bad_dest = dir.join("bad.tzf.gz");
        let bad_url = format!("http://{addr}/bad");
        let err = download_file_atomic_with_policy(&bad_url, &bad_dest, 1024, true, false)
            .expect_err("non-gzip body must fail when expect_gzip = true");
        assert!(err.to_string().contains("not a valid gzip"));
        assert!(!bad_dest.exists());

        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp file leaked after failed download: {leftovers:?}"
        );

        // 4. TempFileGuard cleans up on drop unless disarmed.
        let tmp_guarded = dir.join("guarded.tmp");
        std::fs::write(&tmp_guarded, b"temp").unwrap();
        {
            let _guard = TempFileGuard::new(tmp_guarded.clone());
        }
        assert!(!tmp_guarded.exists());

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snap_and_parse_intent_handles_tinyasr_capitalization_and_punctuation() {
        let lex = RepoLexicon {
            workspace: PathBuf::from("/tmp/morpheus"),
            terms: vec!["voice.rs".into()],
            file_index: vec!["morpheus-runtime/src/voice.rs".into()],
        };

        assert_eq!(
            snap_and_parse_intent("Slash diff.", &lex).cleaned_text,
            "/diff"
        );
        assert_eq!(
            snap_and_parse_intent("Slash undo...", &lex).cleaned_text,
            "/undo"
        );
        assert_eq!(
            snap_and_parse_intent("Slash diff?", &lex).cleaned_text,
            "/diff"
        );
        assert_eq!(
            snap_and_parse_intent("Slash diff,", &lex).cleaned_text,
            "/diff"
        );
        assert_eq!(
            snap_and_parse_intent("Slash swap codex.", &lex).cleaned_text,
            "/swap codex"
        );
        assert_eq!(
            snap_and_parse_intent("Slash worktree auth-fix!", &lex).cleaned_text,
            "/worktree auth-fix"
        );
        // Must not falsely match words starting with a command prefix.
        assert_eq!(
            snap_and_parse_intent("Slash diffing", &lex).cleaned_text,
            "Slash diffing"
        );
        // Exclamation mark after spoken extension snaps cleanly.
        assert_eq!(
            snap_and_parse_intent("Fix voice dot rs!", &lex).cleaned_text,
            "Fix @morpheus-runtime/src/voice.rs!"
        );
    }

    #[test]
    fn tinyasr_silence_padding_and_comma_separated_langs() {
        let clip = vec![0.25f32, -0.5f32, 0.75f32];
        let padded = pad_tinyasr_samples(&clip);
        assert_eq!(
            padded.len(),
            TINYASR_LEAD_SILENCE_SAMPLES + clip.len() + TINYASR_TRAIL_SILENCE_SAMPLES
        );
        assert!(padded[..TINYASR_LEAD_SILENCE_SAMPLES]
            .iter()
            .all(|&s| s == 0.0));
        assert_eq!(
            &padded[TINYASR_LEAD_SILENCE_SAMPLES..TINYASR_LEAD_SILENCE_SAMPLES + clip.len()],
            clip.as_slice()
        );
        assert!(padded[TINYASR_LEAD_SILENCE_SAMPLES + clip.len()..]
            .iter()
            .all(|&s| s == 0.0));

        assert_eq!(parse_tinyasr_langs(None), vec!["en"]);
        assert_eq!(parse_tinyasr_langs(Some("")), vec!["en"]);
        assert_eq!(parse_tinyasr_langs(Some(" , , ")), vec!["en"]);
        assert_eq!(parse_tinyasr_langs(Some("en,es")), vec!["en", "es"]);
        assert_eq!(
            parse_tinyasr_langs(Some(" en , , uk , fr ")),
            vec!["en", "uk", "fr"]
        );
    }

    #[test]
    fn wav_s16le_to_f32_strict_chunk_validation_and_ordering() {
        fn build_chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + payload.len() + (payload.len() & 1));
            out.extend_from_slice(id);
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(payload);
            if payload.len() & 1 == 1 {
                out.push(0);
            }
            out
        }

        fn build_fmt(audio_format: u16, channels: u16, sample_rate: u32, bits: u16) -> Vec<u8> {
            let mut fmt = Vec::with_capacity(16);
            fmt.extend_from_slice(&audio_format.to_le_bytes());
            fmt.extend_from_slice(&channels.to_le_bytes());
            fmt.extend_from_slice(&sample_rate.to_le_bytes());
            let byte_rate = sample_rate
                .saturating_mul(u32::from(channels))
                .saturating_mul(u32::from(bits / 8));
            let block_align = channels.saturating_mul(bits / 8);
            fmt.extend_from_slice(&byte_rate.to_le_bytes());
            fmt.extend_from_slice(&block_align.to_le_bytes());
            fmt.extend_from_slice(&bits.to_le_bytes());
            fmt
        }

        fn wrap_riff(body: &[u8]) -> Vec<u8> {
            let mut wav = Vec::with_capacity(12 + body.len());
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&((4 + body.len()) as u32).to_le_bytes());
            wav.extend_from_slice(b"WAVE");
            wav.extend_from_slice(body);
            wav
        }

        let mut pcm = Vec::new();
        pcm.extend_from_slice(&16_384i16.to_le_bytes());
        pcm.extend_from_slice(&(-16_384i16).to_le_bytes());
        let valid_fmt = build_chunk(b"fmt ", &build_fmt(1, 1, VOICE_SAMPLE_RATE, 16));
        let valid_data = build_chunk(b"data", &pcm);

        // 1. `data` before `fmt ` chunk succeeds and decodes accurately.
        let mut reversed_body = Vec::new();
        reversed_body.extend_from_slice(&valid_data);
        reversed_body.extend_from_slice(&valid_fmt);
        let reversed_wav = wrap_riff(&reversed_body);
        let decoded = wav_s16le_to_f32(&reversed_wav).expect("data-before-fmt WAV should decode");
        assert_eq!(decoded.len(), 2);
        assert!((decoded[0] - 0.5).abs() < 1e-5);
        assert!((decoded[1] + 0.5).abs() < 1e-5);

        // 2. Missing `fmt ` chunk fails closed (no unsafe 44-byte fallback).
        let no_fmt = wrap_riff(&valid_data);
        assert!(wav_s16le_to_f32(&no_fmt).is_err());

        // 3. Missing `data` chunk fails closed.
        let no_data = wrap_riff(&valid_fmt);
        assert!(wav_s16le_to_f32(&no_data).is_err());

        // 4. `channels == 0` is rejected.
        let mut zero_ch_body = Vec::new();
        zero_ch_body.extend_from_slice(&build_chunk(
            b"fmt ",
            &build_fmt(1, 0, VOICE_SAMPLE_RATE, 16),
        ));
        zero_ch_body.extend_from_slice(&valid_data);
        let zero_ch_wav = wrap_riff(&zero_ch_body);
        assert!(wav_s16le_to_f32(&zero_ch_wav).is_err());

        // 5. `u32::MAX` chunk length fails cleanly with zero overflow/panic.
        let mut max_len_body = Vec::new();
        max_len_body.extend_from_slice(b"JUNK");
        max_len_body.extend_from_slice(&u32::MAX.to_le_bytes());
        max_len_body.extend_from_slice(&valid_fmt);
        max_len_body.extend_from_slice(&valid_data);
        let max_len_wav = wrap_riff(&max_len_body);
        assert!(wav_s16le_to_f32(&max_len_wav).is_err());
    }

    #[test]
    fn tinyasr_load_state_guard_resets_on_drop_and_panic() {
        let _lock = crate::test_support::env_lock();
        TINYASR_LOAD_STATE.store(TINYASR_STATE_IDLE, Ordering::Release);
        assert_eq!(tinyasr_status_hint(), None);

        {
            let _guard = LoadStateGuard::enter(TINYASR_STATE_DOWNLOADING);
            assert_eq!(tinyasr_status_hint(), Some("downloading tinyasr model..."));
        }
        assert_eq!(tinyasr_status_hint(), None);
        assert_eq!(
            TINYASR_LOAD_STATE.load(Ordering::Acquire),
            TINYASR_STATE_IDLE
        );

        // Panic unwind resets TINYASR_LOAD_STATE to IDLE.
        let panicked = std::panic::catch_unwind(|| {
            let _guard = LoadStateGuard::enter(TINYASR_STATE_LOADING);
            assert_eq!(tinyasr_status_hint(), Some("loading tinyasr model..."));
            panic!("simulated model loader panic");
        });
        assert!(panicked.is_err());
        assert_eq!(tinyasr_status_hint(), None);
        assert_eq!(
            TINYASR_LOAD_STATE.load(Ordering::Acquire),
            TINYASR_STATE_IDLE
        );

        // Explicit finish_ready transitions to READY and stays READY after drop.
        {
            let guard = LoadStateGuard::enter(TINYASR_STATE_LOADING);
            guard.finish_ready();
        }
        assert_eq!(
            TINYASR_LOAD_STATE.load(Ordering::Acquire),
            TINYASR_STATE_READY
        );
        assert_eq!(tinyasr_status_hint(), None);
        TINYASR_LOAD_STATE.store(TINYASR_STATE_IDLE, Ordering::Release);
    }

    #[test]
    fn tinyasr_pack_override_cache_fingerprint_bounded_read_and_vad_autodownload() {
        let _lock = crate::test_support::env_lock();
        let guard = EnvGuard::capture(&[
            "XDG_DATA_HOME",
            "HOME",
            "MORPHEUS_TINYASR_MODEL",
            "MORPHEUS_TINYASR_PACK",
            "MORPHEUS_TINYASR_NO_DOWNLOAD",
        ]);
        let dir = crate::test_support::temp_dir("tinyasr-finding7");
        let xdg = dir.join("xdg");
        let home = dir.join("home");
        let tinyasr_dir = xdg.join("morpheus/tinyasr");
        std::fs::create_dir_all(&tinyasr_dir).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        guard.set("XDG_DATA_HOME", &xdg);
        guard.set("HOME", &home);
        guard.remove("MORPHEUS_TINYASR_MODEL");
        guard.remove("MORPHEUS_TINYASR_PACK");
        guard.set("MORPHEUS_TINYASR_NO_DOWNLOAD", "1");

        // 1. pack_override isolation: installed en-es-it-pt must NOT satisfy en-ru-uk.
        let default_asr = tinyasr_dir.join("en-es-it-pt.tzf.gz");
        let vad = tinyasr_dir.join("silero_vad.onnx.gz");
        std::fs::write(&default_asr, b"dummy-en-asr").unwrap();
        std::fs::write(&vad, b"dummy-vad").unwrap();

        assert!(discover_local_tinyasr_models_for_pack(None).is_some());
        assert!(discover_local_tinyasr_models_for_pack(Some("en-ru-uk")).is_none());
        assert!(ensure_tinyasr_files(Some("en-ru-uk")).is_err());

        // 2. Cache file fingerprint invalidates when a model file is replaced in-place.
        let fp1 = FileFingerprint::capture(&default_asr).unwrap();
        assert!(fp1.matches_disk());
        std::fs::write(&default_asr, b"replaced-larger-en-asr-payload").unwrap();
        assert!(!fp1.matches_disk());
        let fp2 = FileFingerprint::capture(&default_asr).unwrap();
        assert_ne!(fp1, fp2);

        // 3. read_maybe_gzip_bounded enforces size cap via bounded File read.
        let bounded_file = dir.join("oversize.tzf");
        std::fs::write(&bounded_file, vec![b'A'; 64]).unwrap();
        assert_eq!(
            read_maybe_gzip_bounded(&bounded_file, 64).unwrap().len(),
            64
        );
        assert!(read_maybe_gzip_bounded(&bounded_file, 63).is_err());

        // 4. MORPHEUS_TINYASR_MODEL pointing to an existing file with missing VAD still
        //    allows local-tinyasr when downloads are enabled so VAD auto-downloads.
        let _ = std::fs::remove_file(&vad);
        let custom_asr = dir.join("custom.tzf");
        std::fs::write(&custom_asr, b"custom-asr").unwrap();
        guard.set("MORPHEUS_TINYASR_MODEL", &custom_asr);
        assert!(discover_local_tinyasr_models().is_none());
        assert!(tinyasr_endpoint_available(true));
        assert!(!tinyasr_endpoint_available(false));

        // Non-existent MORPHEUS_TINYASR_MODEL must NOT allow local-tinyasr.
        guard.set("MORPHEUS_TINYASR_MODEL", dir.join("does-not-exist.tzf"));
        assert!(!tinyasr_endpoint_available(true));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tinyasr_downloads_allowed_env_parsing_and_test_gate() {
        // Under cfg!(test), downloads are always disabled.
        assert!(!tinyasr_downloads_allowed());
        assert!(!tinyasr_downloads_allowed_with_env(false, None));
        assert!(!tinyasr_downloads_allowed_with_env(false, Some("0")));

        // Outside test builds, env var parsing disables downloads for truthy flags.
        assert!(tinyasr_downloads_allowed_with_env(true, None));
        assert!(tinyasr_downloads_allowed_with_env(true, Some("")));
        assert!(tinyasr_downloads_allowed_with_env(true, Some("0")));
        assert!(tinyasr_downloads_allowed_with_env(true, Some("false")));
        assert!(!tinyasr_downloads_allowed_with_env(true, Some("1")));
        assert!(!tinyasr_downloads_allowed_with_env(true, Some("true")));
        assert!(!tinyasr_downloads_allowed_with_env(true, Some("YES")));
        assert!(!tinyasr_downloads_allowed_with_env(true, Some(" on ")));
    }

    #[test]
    fn resolve_stt_endpoint_preserves_discovered_non_default_pack() {
        let _lock = crate::test_support::env_lock();
        let guard = EnvGuard::capture(&[
            "MORPHEUS_STT_URL",
            "MORPHEUS_STT_BACKEND",
            "MORPHEUS_TINYASR_MODEL",
            "MORPHEUS_TINYASR_PACK",
            "MORPHEUS_TINYASR_NO_DOWNLOAD",
            "XDG_DATA_HOME",
            "HOME",
        ]);

        for (filename, expected_pack) in [
            ("en-ru-uk.tzf.gz", "en-ru-uk"),
            ("custom.v1.tzf", "custom.v1"),
        ] {
            let dir = crate::test_support::temp_dir(&format!("tinyasr-pack-{expected_pack}"));
            let xdg = dir.join("xdg");
            let home = dir.join("home");
            let tinyasr_dir = xdg.join("morpheus/tinyasr");
            std::fs::create_dir_all(&tinyasr_dir).unwrap();
            std::fs::create_dir_all(&home).unwrap();

            guard.set("XDG_DATA_HOME", &xdg);
            guard.set("HOME", &home);
            guard.remove("MORPHEUS_STT_URL");
            guard.remove("MORPHEUS_STT_BACKEND");
            guard.remove("MORPHEUS_TINYASR_MODEL");
            guard.remove("MORPHEUS_TINYASR_PACK");
            guard.set("MORPHEUS_TINYASR_NO_DOWNLOAD", "1");

            let asr_path = tinyasr_dir.join(filename);
            let vad_path = tinyasr_dir.join("silero_vad.onnx.gz");
            std::fs::write(&asr_path, b"dummy-asr").unwrap();
            std::fs::write(&vad_path, b"dummy-vad").unwrap();

            let ep = resolve_stt_endpoint().expect("resolve local non-default tinyasr pack");
            assert_eq!(ep.label, TINYASR_ENDPOINT_LABEL);
            assert_eq!(ep.url, TINYASR_ENDPOINT_URL);
            assert_eq!(ep.model, expected_pack);

            let discovered = discover_local_tinyasr_models_for_pack(Some(&ep.model))
                .expect("strict pack lookup should find discovered non-default pack");
            assert_eq!(discovered.asr, asr_path);
            assert_eq!(discovered.vad, vad_path);

            let ensured = ensure_tinyasr_files(Some(&ep.model))
                .expect("ensure_tinyasr_files should resolve discovered non-default pack");
            assert_eq!(ensured.asr, asr_path);
            assert_eq!(ensured.vad, vad_path);

            let _ = std::fs::remove_dir_all(&dir);
        }

        // Dot-containing pack names are sanitized safely while rejecting traversal.
        assert_eq!(
            sanitize_tinyasr_pack("custom.v1.tzf").as_deref(),
            Some("custom.v1")
        );
        assert_eq!(sanitize_tinyasr_pack(".hidden"), None);
        assert_eq!(sanitize_tinyasr_pack("bad..pack"), None);
        assert_eq!(sanitize_tinyasr_pack("trailing."), None);
    }

    #[test]
    fn read_maybe_gzip_bounded_allows_gzip_framing_and_caps_decompressed_output() {
        use flate2::write::GzEncoder;
        use flate2::Compression;

        let dir = crate::test_support::temp_dir("tinyasr-gzip-framing");

        // 64 incompressible pseudo-random bytes expand beyond 64 bytes when gzip-framed.
        let mut payload_64 = Vec::with_capacity(64);
        let mut state: u32 = 0x1234_5678;
        for _ in 0..64 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            payload_64.push((state >> 24) as u8);
        }
        let mut enc_64 = GzEncoder::new(Vec::new(), Compression::default());
        enc_64.write_all(&payload_64).unwrap();
        let gz_64 = enc_64.finish().unwrap();
        assert!(
            gz_64.len() > 64,
            "expected gzip framing overhead to exceed 64 bytes, got {}",
            gz_64.len()
        );
        let gz_64_path = dir.join("exact64.tzf.gz");
        std::fs::write(&gz_64_path, &gz_64).unwrap();

        let decoded = read_maybe_gzip_bounded(&gz_64_path, 64)
            .expect("64-byte payload with gzip framing overhead must succeed");
        assert_eq!(decoded, payload_64);

        // 65 decompressed bytes must still be rejected by the strict decompressed size cap.
        let mut payload_65 = payload_64;
        payload_65.push(0xAB);
        let mut enc_65 = GzEncoder::new(Vec::new(), Compression::default());
        enc_65.write_all(&payload_65).unwrap();
        let gz_65 = enc_65.finish().unwrap();
        let gz_65_path = dir.join("over65.tzf.gz");
        std::fs::write(&gz_65_path, &gz_65).unwrap();

        let err = read_maybe_gzip_bounded(&gz_65_path, 64)
            .expect_err("65-byte decompressed gzip payload must fail size limit");
        assert!(
            err.to_string().contains("exceeds size limit (64 bytes)"),
            "unexpected error: {err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tinyasr_pack_name_utf8_multibyte_filenames_never_panic() {
        let _lock = crate::test_support::env_lock();
        let guard = EnvGuard::capture(&[
            "MORPHEUS_STT_URL",
            "MORPHEUS_STT_BACKEND",
            "MORPHEUS_TINYASR_MODEL",
            "MORPHEUS_TINYASR_PACK",
            "MORPHEUS_TINYASR_NO_DOWNLOAD",
            "XDG_DATA_HOME",
            "HOME",
        ]);

        for sample in ["/tmp/модель", "/tmp/語.rs", "/tmp/éab"] {
            assert_eq!(tinyasr_pack_name_from_path(Path::new(sample)), None);
        }

        let dir = crate::test_support::temp_dir("tinyasr-utf8-filenames");
        let xdg = dir.join("xdg");
        let home = dir.join("home");
        std::fs::create_dir_all(&xdg).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(dir.join("silero_vad.onnx"), b"dummy-vad").unwrap();

        guard.set("XDG_DATA_HOME", &xdg);
        guard.set("HOME", &home);
        guard.remove("MORPHEUS_STT_URL");
        guard.remove("MORPHEUS_STT_BACKEND");
        guard.remove("MORPHEUS_TINYASR_PACK");
        guard.set("MORPHEUS_TINYASR_NO_DOWNLOAD", "1");

        for filename in ["модель", "語.rs", "éab"] {
            let model_path = dir.join(filename);
            std::fs::write(&model_path, b"dummy-asr").unwrap();
            guard.set("MORPHEUS_TINYASR_MODEL", &model_path);

            let ep = resolve_stt_endpoint()
                .expect("UTF-8 MORPHEUS_TINYASR_MODEL with silero_vad.onnx must not panic");
            assert_eq!(ep.label, TINYASR_ENDPOINT_LABEL);
            assert_eq!(ep.url, TINYASR_ENDPOINT_URL);
            assert_eq!(ep.model, DEFAULT_TINYASR_PACK);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tinyasr_uppercase_and_double_suffix_packs_round_trip_strict() {
        let _lock = crate::test_support::env_lock();
        let guard = EnvGuard::capture(&[
            "MORPHEUS_STT_URL",
            "MORPHEUS_STT_BACKEND",
            "MORPHEUS_TINYASR_MODEL",
            "MORPHEUS_TINYASR_PACK",
            "MORPHEUS_TINYASR_NO_DOWNLOAD",
            "XDG_DATA_HOME",
            "HOME",
        ]);

        assert_eq!(
            sanitize_tinyasr_pack("en-ru-uk.TZF.GZ").as_deref(),
            Some("en-ru-uk")
        );
        assert_eq!(
            tinyasr_pack_name_from_path(Path::new("/tmp/foo.tzf.tzf")).as_deref(),
            Some("foo.tzf")
        );

        for (filename, expected_pack) in
            [("en-ru-uk.TZF.GZ", "en-ru-uk"), ("foo.tzf.tzf", "foo.tzf")]
        {
            let dir = crate::test_support::temp_dir(&format!("tinyasr-strict-{expected_pack}"));
            let xdg = dir.join("xdg");
            let home = dir.join("home");
            let tinyasr_dir = xdg.join("morpheus/tinyasr");
            std::fs::create_dir_all(&tinyasr_dir).unwrap();
            std::fs::create_dir_all(&home).unwrap();

            guard.set("XDG_DATA_HOME", &xdg);
            guard.set("HOME", &home);
            guard.remove("MORPHEUS_STT_URL");
            guard.remove("MORPHEUS_STT_BACKEND");
            guard.remove("MORPHEUS_TINYASR_MODEL");
            guard.remove("MORPHEUS_TINYASR_PACK");
            guard.set("MORPHEUS_TINYASR_NO_DOWNLOAD", "1");

            let asr_path = tinyasr_dir.join(filename);
            let vad_path = tinyasr_dir.join("silero_vad.onnx.gz");
            std::fs::write(&asr_path, b"dummy-asr").unwrap();
            std::fs::write(&vad_path, b"dummy-vad").unwrap();

            let ep = resolve_stt_endpoint().expect("resolve local tinyasr pack");
            assert_eq!(ep.label, TINYASR_ENDPOINT_LABEL);
            assert_eq!(ep.model, expected_pack);

            let discovered = discover_local_tinyasr_models_for_pack(Some(&ep.model))
                .expect("strict pack lookup should round-trip discovered pack");
            assert_eq!(discovered.asr, asr_path);
            assert_eq!(discovered.vad, vad_path);

            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn tinyasr_discovery_ignores_unsanitizable_filenames_and_round_trips_valid_pack() {
        let _lock = crate::test_support::env_lock();
        let guard = EnvGuard::capture(&[
            "MORPHEUS_STT_URL",
            "MORPHEUS_STT_BACKEND",
            "MORPHEUS_TINYASR_MODEL",
            "MORPHEUS_TINYASR_PACK",
            "MORPHEUS_TINYASR_NO_DOWNLOAD",
            "XDG_DATA_HOME",
            "HOME",
        ]);

        let dir = crate::test_support::temp_dir("tinyasr-unsanitizable");
        let xdg = dir.join("xdg");
        let home = dir.join("home");
        let tinyasr_dir = xdg.join("morpheus/tinyasr");
        std::fs::create_dir_all(&tinyasr_dir).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        guard.set("XDG_DATA_HOME", &xdg);
        guard.set("HOME", &home);
        guard.remove("MORPHEUS_STT_URL");
        guard.remove("MORPHEUS_STT_BACKEND");
        guard.remove("MORPHEUS_TINYASR_MODEL");
        guard.remove("MORPHEUS_TINYASR_PACK");
        guard.set("MORPHEUS_TINYASR_NO_DOWNLOAD", "1");

        let bad_asr = tinyasr_dir.join("en-es-it-pt (1).tzf.gz");
        let valid_asr = tinyasr_dir.join("en-ru-uk.tzf.gz");
        let vad_path = tinyasr_dir.join("silero_vad.onnx.gz");
        std::fs::write(&bad_asr, b"bad-asr").unwrap();
        std::fs::write(&valid_asr, b"valid-asr").unwrap();
        std::fs::write(&vad_path, b"dummy-vad").unwrap();

        let ep = resolve_stt_endpoint().expect("should ignore unsanitizable filename");
        assert_eq!(ep.label, TINYASR_ENDPOINT_LABEL);
        assert_eq!(ep.model, "en-ru-uk");

        let discovered = discover_local_tinyasr_models_for_pack(Some(&ep.model))
            .expect("strict lookup should find en-ru-uk");
        assert_eq!(discovered.asr, valid_asr);
        assert_eq!(discovered.vad, vad_path);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
