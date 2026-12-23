//! Audio preprocessing (doc 08 §§1–2): normalizes the capture to the Phase 1
//! canonical form (PCM i16 mono 16 kHz) and encodes FLAC for upload — lossless
//! at ~50–60% of the WAV size, accepted by the Whisper APIs.

use rubato::{Fft, FixedSync, Resampler};
use wren_core::PortError;

/// Canonical rate: it is what Whisper consumes internally — sending more just
/// wastes bandwidth (doc 08 §1).
pub const TARGET_RATE: u32 = 16_000;

/// Downmix to mono (channel average) + resample to 16 kHz.
/// Returns `(samples_16k_mono, 16_000)`; if the input is already in canonical
/// form, it passes through at no cost.
pub fn normalize(samples: &[i16], sample_rate: u32, channels: u16) -> (Vec<i16>, u32) {
    let mono = downmix_to_mono(samples, channels);
    if sample_rate == TARGET_RATE {
        return (mono, TARGET_RATE);
    }
    (resample_to_16k(&mono, sample_rate), TARGET_RATE)
}

fn downmix_to_mono(samples: &[i16], channels: u16) -> Vec<i16> {
    let channels = channels.max(1) as usize;
    if channels == 1 {
        return samples.to_vec();
    }
    samples
        .chunks_exact(channels)
        .map(|frame| {
            let sum: i32 = frame.iter().map(|&s| s as i32).sum();
            (sum / channels as i32) as i16
        })
        .collect()
}

fn resample_to_16k(mono: &[i16], in_rate: u32) -> Vec<i16> {
    use audioadapter_buffers::direct::InterleavedSlice;

    let input: Vec<f32> = mono.iter().map(|&s| s as f32 / 32768.0).collect();

    // Synchronous fixed-ratio Fft: more than enough quality for speech and
    // stateless across clips (a fresh resampler per clip is cheap next to
    // recording).
    let chunk = 1024;
    let mut resampler = match Fft::<f32>::new(
        in_rate as usize,
        TARGET_RATE as usize,
        chunk,
        1,
        1,
        FixedSync::Input,
    ) {
        Ok(r) => r,
        // Exotic rate that rubato refuses: better to deliver the original audio
        // (let the provider resample itself) than to lose the dictation.
        Err(_) => return mono.to_vec(),
    };

    let n_out = resampler.process_all_needed_output_len(input.len());
    let mut out = vec![0.0f32; n_out];
    let input_adapter = match InterleavedSlice::new(input.as_slice(), 1, input.len()) {
        Ok(a) => a,
        Err(_) => return mono.to_vec(),
    };
    let mut output_adapter = match InterleavedSlice::new_mut(out.as_mut_slice(), 1, n_out) {
        Ok(a) => a,
        Err(_) => return mono.to_vec(),
    };

    let written = match resampler.process_all_into_buffer(
        &input_adapter,
        &mut output_adapter,
        input.len(),
        None,
    ) {
        Ok((_read, written)) => written,
        Err(_) => return mono.to_vec(),
    };
    out.truncate(written);

    out.iter()
        .map(|&s| (s.clamp(-1.0, 1.0) * 32767.0) as i16)
        .collect()
}

/// Linear-interpolation resampler for the live tap (mono, 1 channel).
/// Stateful across arbitrary block sizes; trades the FFT's anti-alias quality
/// for zero-latency incremental output while the user speaks (`normalize`
/// stays the batch path).
pub struct LinearResampler {
    /// Input samples per output sample (`in_rate / out_rate`).
    step: f64,
    /// Fractional position of the next output sample in `buf`.
    pos: f64,
    buf: Vec<f32>,
}

impl LinearResampler {
    /// Creates a stateful linear-interpolation resampler. Callers skip
    /// resampling when the input and output rates are equal.
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        LinearResampler {
            step: in_rate as f64 / out_rate.max(1) as f64,
            pos: 0.0,
            buf: Vec::new(),
        }
    }

    pub fn push(&mut self, input: &[i16], out: &mut Vec<i16>) {
        self.buf.extend(input.iter().map(|&s| s as f32));
        loop {
            let i = self.pos.floor() as usize;
            if i + 1 >= self.buf.len() {
                break;
            }
            let frac = (self.pos - i as f64) as f32;
            let a = self.buf[i];
            let b = self.buf[i + 1];
            let v = (a + (b - a) * frac)
                .round()
                .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
            out.push(v);
            self.pos += self.step;
        }
        // Keep the sample at floor(pos): it is the left endpoint of the next
        // interpolation. Everything before it is done.
        let drop_n = (self.pos.floor() as usize).min(self.buf.len().saturating_sub(1));
        if drop_n > 0 {
            self.buf.drain(..drop_n);
            self.pos -= drop_n as f64;
        }
    }
}

/// Stateful canonicalizer for the live tap: accepts interleaved i16 device
/// samples in arbitrary callback-sized blocks and emits 16 kHz mono i16.
/// The batch path is `normalize`; this one can run while the user speaks.
pub struct LiveNormalizer {
    channels: usize,
    /// Interleaved samples of an incomplete frame split across callbacks.
    carry: Vec<i16>,
    resampler: Option<LinearResampler>,
}

impl LiveNormalizer {
    pub fn new(sample_rate: u32, channels: u16) -> Self {
        let channels = channels.max(1) as usize;
        let resampler = if sample_rate == TARGET_RATE || sample_rate == 0 {
            None
        } else {
            Some(LinearResampler::new(sample_rate, TARGET_RATE))
        };
        LiveNormalizer {
            channels,
            carry: Vec::new(),
            resampler,
        }
    }

    /// Feeds interleaved i16 device samples; appends canonical (16 kHz mono
    /// i16) samples to `out`.
    pub fn push_interleaved(&mut self, data: &[i16], out: &mut Vec<i16>) {
        if data.is_empty() {
            return;
        }
        let mut buf = std::mem::take(&mut self.carry);
        buf.extend_from_slice(data);
        let frame_len = self.channels;
        let frames = buf.len() / frame_len;
        let consumed = frames * frame_len;

        let mut mono: Vec<i16> = Vec::with_capacity(frames);
        for frame in buf[..consumed].chunks_exact(frame_len) {
            if frame_len == 1 {
                mono.push(frame[0]);
            } else {
                let sum: i32 = frame.iter().map(|&s| s as i32).sum();
                mono.push((sum / frame_len as i32) as i16);
            }
        }
        self.carry = buf[consumed..].to_vec();

        match &mut self.resampler {
            None => out.extend_from_slice(&mono),
            Some(r) => r.push(&mono, out),
        }
    }
}

/// Encodes PCM i16 mono as FLAC in memory (smaller upload than WAV,
/// lossless — doc 08 §2).
pub fn encode_flac(samples: &[i16], sample_rate: u32) -> Result<Vec<u8>, PortError> {
    use flacenc::component::BitRepr;
    use flacenc::error::Verify;

    let flac_err = |e: &dyn std::fmt::Debug| PortError::Other(format!("encode FLAC: {e:?}"));

    // The flacenc API takes i32 even for 16-bit (bits_per_sample decides).
    let samples_i32: Vec<i32> = samples.iter().map(|&s| s as i32).collect();
    let config = flacenc::config::Encoder::default()
        .into_verified()
        .map_err(|e| flac_err(&e))?;
    let source =
        flacenc::source::MemSource::from_samples(&samples_i32, 1, 16, sample_rate as usize);
    let stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size)
        .map_err(|e| flac_err(&e))?;

    let mut sink = flacenc::bitsink::ByteSink::new();
    stream.write(&mut sink).map_err(|e| flac_err(&e))?;
    Ok(sink.as_slice().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downmix_stereo_averages_the_channels() {
        // Interleaved L/R frames: [100, 200], [-50, 50], [0, 1000]
        let stereo = [100i16, 200, -50, 50, 0, 1000];
        let (mono, rate) = normalize(&stereo, 16_000, 2);
        assert_eq!(rate, 16_000);
        assert_eq!(mono, vec![150, 0, 500]);
    }

    #[test]
    fn resample_48k_to_16k_produces_a_third_of_the_samples() {
        // 1 s of 440 Hz sine wave @ 48 kHz.
        let input: Vec<i16> = (0..48_000)
            .map(|i| {
                let t = i as f32 / 48_000.0;
                ((t * 440.0 * std::f32::consts::TAU).sin() * 16_000.0) as i16
            })
            .collect();
        let (out, rate) = normalize(&input, 48_000, 1);
        assert_eq!(rate, 16_000);
        let expected = 16_000f64;
        assert!(
            (out.len() as f64 - expected).abs() / expected < 0.05,
            "expected ~16000 samples, got {}",
            out.len()
        );
    }

    #[test]
    fn sixteen_khz_mono_passes_through_unchanged() {
        let input = vec![1i16, 2, 3, 4, 5];
        let (out, rate) = normalize(&input, 16_000, 1);
        assert_eq!(rate, 16_000);
        assert_eq!(out, input);
    }

    #[test]
    fn encode_flac_starts_with_magic() {
        let samples = vec![0i16; 16_000];
        let flac = encode_flac(&samples, 16_000).unwrap();
        assert_eq!(&flac[..4], b"fLaC");
    }

    #[test]
    fn live_normalizer_passes_16k_mono_through() {
        let mut n = LiveNormalizer::new(16_000, 1);
        let mut out = Vec::new();
        n.push_interleaved(&[10, -20, 30], &mut out);
        n.push_interleaved(&[], &mut out);
        n.push_interleaved(&[40], &mut out);
        assert_eq!(out, vec![10, -20, 30, 40]);
    }

    #[test]
    fn live_normalizer_handles_stereo_frames_split_across_callbacks() {
        let mut n = LiveNormalizer::new(16_000, 2);
        let mut out = Vec::new();
        // Stereo frames [100, 200], [-50, 50] split mid-frame.
        n.push_interleaved(&[100], &mut out);
        assert!(out.is_empty(), "no complete frame yet");
        n.push_interleaved(&[200, -50], &mut out);
        assert_eq!(out, vec![150], "first frame completes; second is half-fed");
        n.push_interleaved(&[50, 0, 1000], &mut out);
        assert_eq!(out, vec![150, 0, 500]);
    }

    #[test]
    fn live_normalizer_downmixes_and_resamples_48k_stereo() {
        const FRAMES: usize = 4800; // 100 ms at 48 kHz
        let mut n = LiveNormalizer::new(48_000, 2);
        let mut out = Vec::new();
        // Interleaved stereo pairs of [1000, 1000], fed in odd chunks.
        let data: Vec<i16> = vec![1000; FRAMES * 2];
        for chunk in data.chunks(301) {
            n.push_interleaved(chunk, &mut out);
        }
        // 48 kHz → 16 kHz: one output per three input frames (within ±1).
        assert!(
            (out.len() as i64 - (FRAMES / 3) as i64).abs() <= 1,
            "len={}",
            out.len()
        );
        assert!(
            out.iter().all(|&s| (s - 1000).abs() <= 1),
            "got {:?}",
            &out[..4]
        );
    }
}
