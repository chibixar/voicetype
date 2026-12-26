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
        // Brief tail capture so the final syllable isn't clipped before stopping pw-record
        thread::sleep(std::time::Duration::from_millis(60));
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
        encode_wav(&pcm)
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
}
