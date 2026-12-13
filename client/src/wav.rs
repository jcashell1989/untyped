//! Pure-Rust 16 kHz mono PCM16 WAV encoder with windowed-sinc anti-aliasing resampling.

pub const TARGET_SAMPLE_RATE: u32 = 16_000;
/// Maximum audio upload size (25 MiB), matching the gateway default `MAX_AUDIO_BYTES`.
pub const MAX_AUDIO_UPLOAD_BYTES: usize = 25 * 1024 * 1024;
/// -72.2 dBFS peak threshold catches hardware/TCC-muted digital zeros without clipping quiet speech.
pub const SILENCE_PEAK_THRESHOLD: u16 = 8;

/// Downmix interleaved multi-channel f32 samples and resample to 16 kHz mono PCM16
/// using a Hann-windowed sinc low-pass filter to prevent high-frequency aliasing.
#[cfg(any(target_os = "macos", test))]
pub fn resample_f32_to_pcm16_16k(
    interleaved: &[f32],
    channels: usize,
    source_rate: u32,
) -> Vec<i16> {
    if interleaved.is_empty() || channels == 0 || source_rate == 0 {
        return Vec::new();
    }
    let frames = interleaved.len() / channels;
    if frames == 0 {
        return Vec::new();
    }
    let mut mono = Vec::with_capacity(frames);
    let inv_ch = 1.0_f32 / (channels as f32);
    for frame in 0..frames {
        let base = frame * channels;
        let mut sum = 0.0_f32;
        for ch in 0..channels {
            sum += interleaved[base + ch];
        }
        mono.push(sum * inv_ch);
    }

    if source_rate == TARGET_SAMPLE_RATE {
        return mono.into_iter().map(f32_to_i16).collect();
    }

    let ratio = source_rate as f64 / TARGET_SAMPLE_RATE as f64;
    let out_len = ((mono.len() as f64) / ratio).floor().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);

    // Cutoff at 0.45 of the target Nyquist (scaled by 1/ratio when downsampling).
    let cutoff = if ratio > 1.0 { 0.45 / ratio } else { 0.45 };
    let half_taps = (8.0 * ratio.max(1.0)).ceil() as isize;
    let window_radius = half_taps as f64;
    let max_idx = (mono.len() - 1) as isize;

    for i in 0..out_len {
        let center = (i as f64) * ratio;
        let center_idx = center.floor() as isize;
        let start = (center_idx - half_taps + 1).max(0);
        let end = (center_idx + half_taps).min(max_idx);

        let mut acc = 0.0_f64;
        let mut weight_sum = 0.0_f64;
        for idx in start..=end {
            let x = (idx as f64) - center;
            let norm = x / window_radius;
            if norm.abs() >= 1.0 {
                continue;
            }
            let sinc = if x.abs() < 1e-9 {
                1.0
            } else {
                let arg = std::f64::consts::PI * 2.0 * cutoff * x;
                arg.sin() / arg
            };
            let hann = 0.5 * (1.0 + (std::f64::consts::PI * norm).cos());
            let weight = sinc * hann;
            acc += (mono[idx as usize] as f64) * weight;
            weight_sum += weight;
        }
        let sample = if weight_sum.abs() > 1e-12 {
            (acc / weight_sum) as f32
        } else {
            mono[center_idx.clamp(0, max_idx) as usize]
        };
        out.push(f32_to_i16(sample));
    }
    out
}

#[cfg(any(target_os = "macos", test))]
fn f32_to_i16(sample: f32) -> i16 {
    let clamped = sample.clamp(-1.0, 1.0);
    (clamped * 32767.0).round() as i16
}

/// Wrap raw 16 kHz mono little-endian PCM16 bytes in a standard 44-byte RIFF/WAV header.
pub fn wrap_pcm16_bytes_as_wav(pcm_bytes: &[u8], sample_rate: u32) -> Vec<u8> {
    let data_len = pcm_bytes.len() as u32;
    let byte_rate = sample_rate * 2;
    let mut out = Vec::with_capacity(44 + pcm_bytes.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes()); // PCM chunk size
    out.extend_from_slice(&1_u16.to_le_bytes()); // PCM format
    out.extend_from_slice(&1_u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes()); // block align
    out.extend_from_slice(&16_u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm_bytes);
    out
}

#[cfg(any(target_os = "macos", test))]
pub fn encode_pcm16_samples_as_wav(samples: &[i16], sample_rate: u32) -> Vec<u8> {
    let mut pcm = Vec::with_capacity(samples.len() * 2);
    for &sample in samples {
        pcm.extend_from_slice(&sample.to_le_bytes());
    }
    wrap_pcm16_bytes_as_wav(&pcm, sample_rate)
}

/// Normalize either raw 16 kHz mono PCM16 bytes or a streaming WAV byte stream into a
/// well-formed WAV buffer with exact RIFF/data lengths.
#[cfg(any(target_os = "linux", test))]
pub fn normalize_pcm16_or_wav(bytes: &[u8], sample_rate: u32) -> Vec<u8> {
    if bytes.len() >= 44 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        let mut pos = 12;
        while pos + 8 <= bytes.len() {
            let chunk_id = &bytes[pos..pos + 4];
            let chunk_size = u32::from_le_bytes([
                bytes[pos + 4],
                bytes[pos + 5],
                bytes[pos + 6],
                bytes[pos + 7],
            ]) as usize;
            pos += 8;
            if chunk_id == b"data" {
                let mut pcm = &bytes[pos..];
                if pcm.len() % 2 == 1 {
                    pcm = &pcm[..pcm.len() - 1];
                }
                return wrap_pcm16_bytes_as_wav(pcm, sample_rate);
            }
            pos = pos.saturating_add(chunk_size + (chunk_size % 2));
        }
    }
    let aligned_len = bytes.len() - (bytes.len() % 2);
    wrap_pcm16_bytes_as_wav(&bytes[..aligned_len], sample_rate)
}

/// Return the peak absolute sample amplitude of a 16-bit PCM RIFF/WAV buffer, or None if
/// the buffer is not a parseable PCM16 WAV.
pub fn wav_pcm16_peak(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut is_pcm16 = false;
    let mut data_slice: Option<&[u8]> = None;
    let mut pos = 12;
    while pos + 8 <= bytes.len() {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        pos += 8;
        if chunk_id == b"fmt " {
            if chunk_size >= 16 && pos + 16 <= bytes.len() {
                let audio_format = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]);
                let bits_per_sample = u16::from_le_bytes([bytes[pos + 14], bytes[pos + 15]]);
                is_pcm16 = audio_format == 1 && bits_per_sample == 16;
            }
        } else if chunk_id == b"data" {
            let end = if chunk_size == u32::MAX as usize {
                bytes.len()
            } else {
                pos.saturating_add(chunk_size).min(bytes.len())
            };
            data_slice = Some(&bytes[pos..end]);
            if is_pcm16 || chunk_size == u32::MAX as usize {
                break;
            }
        }
        let padded = chunk_size.saturating_add(chunk_size % 2);
        match pos.checked_add(padded) {
            Some(next) => pos = next,
            None => break,
        }
    }
    if !is_pcm16 {
        return None;
    }
    let pcm = data_slice?;
    let mut peak: u16 = 0;
    for &chunk in pcm.as_chunks::<2>().0 {
        let sample = i16::from_le_bytes(chunk);
        peak = peak.max(sample.unsigned_abs());
    }
    Some(peak)
}

/// Validate that a local file buffer is a non-empty, bounded RIFF/WAVE audio file
/// before sending it to the dictation gateway.
pub fn validate_wav_upload(bytes: &[u8], max_bytes: usize) -> Result<(), String> {
    if bytes.is_empty() {
        return Err("audio file is empty".to_string());
    }
    if bytes.len() > max_bytes {
        return Err(format!(
            "audio file is too large ({} bytes; maximum supported size is {} bytes)",
            bytes.len(),
            max_bytes
        ));
    }
    if bytes.len() <= 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("unsupported audio file: expected a RIFF/WAVE (.wav) file".to_string());
    }

    let mut has_valid_fmt = false;
    let mut data_len: usize = 0;
    let mut pos = 12;
    while pos + 8 <= bytes.len() {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        pos += 8;
        if chunk_id == b"fmt " {
            if chunk_size >= 16 && pos + 16 <= bytes.len() {
                let audio_format = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]);
                let channels = u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]);
                let sample_rate = u32::from_le_bytes([
                    bytes[pos + 4],
                    bytes[pos + 5],
                    bytes[pos + 6],
                    bytes[pos + 7],
                ]);
                let bits_per_sample = u16::from_le_bytes([bytes[pos + 14], bytes[pos + 15]]);
                if audio_format != 1 {
                    return Err(format!(
                        "unsupported WAV audio format ({audio_format}); expected uncompressed PCM (1)"
                    ));
                }
                if channels == 0 || channels > 2 {
                    return Err(format!(
                        "unsupported WAV channel count ({channels}); expected mono (1) or stereo (2)"
                    ));
                }
                if !matches!(bits_per_sample, 8 | 16 | 24 | 32) {
                    return Err(format!(
                        "unsupported WAV bit depth ({bits_per_sample}-bit PCM)"
                    ));
                }
                if sample_rate == 0 {
                    return Err("invalid WAV sample rate (0 Hz)".to_string());
                }
                has_valid_fmt = true;
            }
        } else if chunk_id == b"data" {
            let available = bytes.len().saturating_sub(pos);
            if chunk_size != u32::MAX as usize && available < chunk_size {
                return Err(format!(
                    "truncated WAV file: header declares {chunk_size} audio bytes, found {available}"
                ));
            }
            let declared = if chunk_size == u32::MAX as usize {
                available
            } else {
                chunk_size
            };
            data_len = data_len.saturating_add(declared);
        }
        let padded = chunk_size.saturating_add(chunk_size % 2);
        match pos.checked_add(padded) {
            Some(next) => pos = next,
            None => break,
        }
    }

    if !has_valid_fmt {
        return Err("unsupported audio file: missing valid WAV format header".to_string());
    }
    if data_len == 0 {
        return Err("audio file contains no audio samples".to_string());
    }
    Ok(())
}

/// Return true when a PCM16 WAV buffer is digital silence (at or below SILENCE_PEAK_THRESHOLD).
pub fn is_silent_wav(bytes: &[u8]) -> bool {
    wav_pcm16_peak(bytes).is_some_and(|peak| peak <= SILENCE_PEAK_THRESHOLD)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_48k_stereo_to_16k_mono_wav() {
        assert!(resample_f32_to_pcm16_16k(&[0.5_f32], 2, 48_000).is_empty());
        let stereo_48k = vec![0.5_f32; 4800 * 2]; // 100 ms stereo at 48 kHz
        let pcm = resample_f32_to_pcm16_16k(&stereo_48k, 2, 48_000);
        assert_eq!(pcm.len(), 1600);
        assert!(pcm.iter().all(|&s| (s - 16384).abs() <= 2));

        let wav = encode_pcm16_samples_as_wav(&pcm, TARGET_SAMPLE_RATE);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 44 + 1600 * 2);
    }

    #[test]
    fn attenuates_out_of_band_high_frequency_tone_when_downsampling() {
        // 14 kHz tone at 48 kHz is above 16 kHz Nyquist (8 kHz) and would alias to 2 kHz
        // without a low-pass filter; windowed-sinc resampling must strongly suppress it.
        let n = 4800; // 100 ms at 48 kHz
        let tone: Vec<f32> = (0..n)
            .map(|i| (2.0 * std::f64::consts::PI * 14_000.0 * (i as f64) / 48_000.0).sin() as f32)
            .collect();
        let pcm = resample_f32_to_pcm16_16k(&tone, 1, 48_000);
        // Inspect interior away from start/end filter edge transients.
        let interior = &pcm[32..pcm.len() - 32];
        let peak = interior.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(
            peak < 500,
            "expected strong anti-aliasing attenuation (>36 dB), got peak {peak}"
        );
    }

    #[test]
    fn normalizes_streaming_wav_header_with_unknown_size() {
        let mut streaming = wrap_pcm16_bytes_as_wav(&[1, 2, 3, 4], TARGET_SAMPLE_RATE);
        streaming[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        streaming[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        let fixed = normalize_pcm16_or_wav(&streaming, TARGET_SAMPLE_RATE);
        assert_eq!(fixed.len(), 48);
        assert_eq!(u32::from_le_bytes(fixed[40..44].try_into().unwrap()), 4);
    }

    #[test]
    fn detects_silent_and_non_silent_pcm16_wav() {
        let zeros = encode_pcm16_samples_as_wav(&vec![0_i16; 1600], TARGET_SAMPLE_RATE);
        assert_eq!(wav_pcm16_peak(&zeros), Some(0));
        assert!(is_silent_wav(&zeros));

        let dither = encode_pcm16_samples_as_wav(&[0, 4, -8, 2], TARGET_SAMPLE_RATE);
        assert_eq!(wav_pcm16_peak(&dither), Some(8));
        assert!(is_silent_wav(&dither));

        let speech = encode_pcm16_samples_as_wav(&[0, 50, -120, 10], TARGET_SAMPLE_RATE);
        assert_eq!(wav_pcm16_peak(&speech), Some(120));
        assert!(!is_silent_wav(&speech));

        let min_sample = encode_pcm16_samples_as_wav(&[i16::MIN], TARGET_SAMPLE_RATE);
        assert_eq!(wav_pcm16_peak(&min_sample), Some(32768));
        assert!(!is_silent_wav(&min_sample));

        assert_eq!(wav_pcm16_peak(b"not a wav"), None);
        assert!(!is_silent_wav(b"not a wav"));
    }

    #[test]
    fn validates_wav_uploads_before_sending() {
        let valid = encode_pcm16_samples_as_wav(&[0, 50, -120, 10], TARGET_SAMPLE_RATE);
        assert!(validate_wav_upload(&valid, MAX_AUDIO_UPLOAD_BYTES).is_ok());

        let err = validate_wav_upload(&[], MAX_AUDIO_UPLOAD_BYTES).expect_err("empty must fail");
        assert!(err.contains("empty"));

        let err = validate_wav_upload(b"-----BEGIN PRIVATE KEY-----", MAX_AUDIO_UPLOAD_BYTES)
            .expect_err("non-wav must fail");
        assert!(err.contains("RIFF/WAVE"));

        let header_only = wrap_pcm16_bytes_as_wav(&[], TARGET_SAMPLE_RATE);
        let err = validate_wav_upload(&header_only, MAX_AUDIO_UPLOAD_BYTES)
            .expect_err("header-only wav must fail");
        assert!(err.contains("RIFF/WAVE") || err.contains("no audio"));

        let err = validate_wav_upload(&valid, valid.len() - 1).expect_err("oversized must fail");
        assert!(err.contains("too large"));

        let mut truncated = valid.clone();
        truncated.pop();
        let err = validate_wav_upload(&truncated, MAX_AUDIO_UPLOAD_BYTES)
            .expect_err("truncated must fail");
        assert!(err.contains("truncated"));

        let mut non_pcm = valid.clone();
        non_pcm[20..22].copy_from_slice(&3_u16.to_le_bytes()); // IEEE float instead of PCM
        let err =
            validate_wav_upload(&non_pcm, MAX_AUDIO_UPLOAD_BYTES).expect_err("non-pcm must fail");
        assert!(err.contains("uncompressed PCM"));
    }
}
