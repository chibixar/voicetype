use anyhow::{Context, Result};
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

const SAMPLE_RATE: u32 = 16_000;
const CHANNELS: u16 = 1;
const BITS_PER_SAMPLE: u16 = 16;
const MAX_PCM_BYTES: usize = SAMPLE_RATE as usize * 2 * 300; // 5 minutes max (~9.6 MB)

pub struct AudioRecorder {
    child: Arc<Mutex<Option<Child>>>,
    stop_flag: Arc<AtomicBool>,
    reader_thread: Option<JoinHandle<Vec<u8>>>,
}

impl AudioRecorder {
    pub fn start(level: Arc<AtomicU32>) -> Result<Self> {
        level.store(0.0f32.to_bits(), Ordering::Relaxed);

        let mut child = Command::new("pw-record")
            .args([
                "--format=s16",
                "--rate=16000",
                "--channels=1",
                "--raw",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Failed to start pw-record")?;

        let mut stdout = child.stdout.take().context("Failed to capture pw-record stdout")?;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);
        let level_clone = Arc::clone(&level);

        let reader_thread = thread::spawn(move || {
            let mut pcm = Vec::with_capacity(SAMPLE_RATE as usize * 2 * 10);
            let mut buf = [0u8; 1024]; // 32ms chunks at 16kHz s16 mono
            let mut smoothed = 0.0f32;

            while !stop_clone.load(Ordering::Relaxed) {
                match stdout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if pcm.len() + n <= MAX_PCM_BYTES {
                            pcm.extend_from_slice(&buf[..n]);
                        } else {
                            break;
                        }
                        let samples = n / 2;
                        if samples > 0 {
                            let mut sum_sq = 0.0f64;
                            for chunk in buf[..samples * 2].chunks_exact(2) {
                                let s = i16::from_le_bytes([chunk[0], chunk[1]]) as f64 / 32768.0;
                                sum_sq += s * s;
                            }
                            let rms = (sum_sq / samples as f64).sqrt() as f32;
                            // Boost speech range (0.01..0.25) into 0.0..1.0
                            let norm = (rms * 5.5).clamp(0.0, 1.0);
                            smoothed = smoothed * 0.45 + norm * 0.55;
                            level_clone.store(smoothed.to_bits(), Ordering::Relaxed);
                        }
                    }
                    Err(_) => break,
                }
            }
            level_clone.store(0.0f32.to_bits(), Ordering::Relaxed);
            pcm
        });

        Ok(Self {
            child: Arc::new(Mutex::new(Some(child))),
            stop_flag,
            reader_thread: Some(reader_thread),
        })
    }

    fn kill_child(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut c) = guard.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    pub fn stop_to_wav(mut self) -> Vec<u8> {
        // Brief tail capture so the final word isn't clipped when pressing the shortcut right as speech ends
        thread::sleep(std::time::Duration::from_millis(120));
        self.kill_child();
        let pcm = self
            .reader_thread
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        // Require at least ~0.25s of audio (8000 bytes at 16kHz s16 mono)
        if pcm.len() < 8000 {
            return Vec::new();
        }
        let trimmed = trim_silence(&pcm);
        if trimmed.len() < 4800 {
            return Vec::new();
        }
        encode_wav(trimmed)
    }

    pub fn cancel(mut self) {
        self.kill_child();
        if let Some(h) = self.reader_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for AudioRecorder {
    fn drop(&mut self) {
        self.kill_child();
    }
}

/// Trims leading and trailing near-silence from 16 kHz s16le mono PCM while
/// keeping ~120ms of padding on each side so soft consonants are never clipped.
fn trim_silence(pcm: &[u8]) -> &[u8] {
    const FRAME_BYTES: usize = 640; // 20ms at 16kHz * 2 bytes
    const PAD_FRAMES: usize = 8; // 160ms padding on each side
    const RMS_THRESHOLD: f64 = 0.008;

    let total_frames = pcm.len() / FRAME_BYTES;
    if total_frames <= PAD_FRAMES * 2 {
        return pcm;
    }

    let is_voiced = |frame_idx: usize| -> bool {
        let start = frame_idx * FRAME_BYTES;
        let slice = &pcm[start..start + FRAME_BYTES];
        let mut sum_sq = 0.0f64;
        for chunk in slice.chunks_exact(2) {
            let s = i16::from_le_bytes([chunk[0], chunk[1]]) as f64 / 32768.0;
            sum_sq += s * s;
        }
        let rms = (sum_sq / (FRAME_BYTES / 2) as f64).sqrt();
        rms >= RMS_THRESHOLD
    };

    let Some(first) = (0..total_frames).find(|&i| is_voiced(i)) else {
        return &[];
    };
    let last = (0..total_frames)
        .rev()
        .find(|&i| is_voiced(i))
        .unwrap_or(first);

    let start_frame = first.saturating_sub(PAD_FRAMES);
    let end_frame = (last + 1 + PAD_FRAMES).min(total_frames);
    &pcm[start_frame * FRAME_BYTES..end_frame * FRAME_BYTES]
}

fn encode_wav(pcm: &[u8]) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let byte_rate = SAMPLE_RATE * CHANNELS as u32 * (BITS_PER_SAMPLE as u32 / 8);
    let block_align = CHANNELS * (BITS_PER_SAMPLE / 8);

    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&CHANNELS.to_le_bytes());
    out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_16khz_mono_wav_header() {
        let pcm = vec![0u8; 3200]; // 100ms
        let wav = encode_wav(&pcm);
        assert_eq!(wav.len(), 44 + 3200);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 3200);
    }

    #[test]
    fn trims_leading_and_trailing_silence_with_padding() {
        // 1s silence + 0.2s loud tone + 1s silence (at 32000 bytes/sec)
        let mut pcm = vec![0u8; 32_000];
        for _ in 0..3_200 {
            pcm.extend_from_slice(&8000i16.to_le_bytes());
        }
        pcm.extend_from_slice(&vec![0u8; 32_000]);

        let trimmed = trim_silence(&pcm);
        // Should be much shorter than original 70400 bytes, but include 240ms padding + 200ms tone
        assert!(trimmed.len() < 20_000);
        assert!(trimmed.len() >= 12_800);
    }

    #[test]
    fn returns_empty_for_pure_silence() {
        let silent = vec![0u8; 64_000];
        assert!(trim_silence(&silent).is_empty());
    }
}
