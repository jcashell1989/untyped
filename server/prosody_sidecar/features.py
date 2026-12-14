"""Word forced alignment, WavLM-Base+ embeddings, and utterance-normalized acoustic features."""

from __future__ import annotations

import io
import math
import re
from dataclasses import dataclass
from typing import Any

import numpy as np

FUNCTION_WORDS = frozenset(
    {
        "the",
        "a",
        "an",
        "to",
        "of",
        "in",
        "on",
        "for",
        "with",
        "at",
        "by",
        "from",
        "as",
        "is",
        "are",
        "was",
        "were",
        "be",
        "been",
        "being",
        "i",
        "like",
        "it",
        "its",
        "and",
        "or",
        "but",
        "if",
        "so",
        "than",
        "that",
        "into",
        "about",
        "up",
        "out",
    }
)


@dataclass(frozen=True, slots=True)
class ExtractedProsodyFeatures:
    words: tuple[str, ...]
    word_features: np.ndarray
    intonation_features: np.ndarray


def clean_words_for_alignment(text: str) -> list[tuple[str, str]]:
    """Return (display_word, aligner_token) pairs with punctuation/markup stripped for MMS_FA."""
    cleaned = text.replace("**", "").replace("*", "")
    pairs: list[tuple[str, str]] = []
    for token in cleaned.split():
        fa_token = re.sub(r"[^a-z']", "", token.lower().replace("\u2019", "'"))
        if fa_token:
            pairs.append((token, fa_token))
    return pairs


def normalize_waveform(audio: np.ndarray, sample_rate: int) -> np.ndarray:
    """Convert audio to mono 16 kHz peak-normalized float32."""
    import librosa

    mono = audio.mean(axis=1) if audio.ndim > 1 else audio
    if sample_rate != 16000:
        mono = librosa.resample(
            mono.astype(np.float32), orig_sr=sample_rate, target_sr=16000
        )
    peak = float(np.max(np.abs(mono))) if len(mono) else 0.0
    if peak > 1e-6:
        mono = mono / peak
    return mono.astype(np.float32)


def decode_audio_bytes(raw: bytes) -> np.ndarray:
    import soundfile as sf

    audio, sample_rate = sf.read(io.BytesIO(raw), dtype="float32")
    return normalize_waveform(audio, sample_rate)


class ProsodyFeatureExtractor:
    """GPU-backed MMS_FA + WavLM-Base+ FP16 extractor with utterance-normalized F0/RMS/duration."""

    def __init__(
        self, device: str = "cuda", wavlm_model: str = "microsoft/wavlm-base-plus"
    ) -> None:
        import torch
        import torchaudio
        from transformers import AutoModel

        self.device = device
        self._torch = torch
        bundle = torchaudio.pipelines.MMS_FA
        use_fp16 = device.startswith("cuda")
        self._use_fp16 = use_fp16
        self._fa_model: Any = bundle.get_model().to(device)
        if use_fp16:
            self._fa_model = self._fa_model.half()
        self._fa_model.eval()
        self._fa_tokenizer = bundle.get_tokenizer()
        self._fa_aligner = bundle.get_aligner()

        self._wavlm: Any = AutoModel.from_pretrained(
            wavlm_model,
            dtype=torch.float16 if use_fp16 else torch.float32,
        ).to(device)
        self._wavlm.eval()

    def extract(self, audio: np.ndarray, text: str) -> ExtractedProsodyFeatures | None:
        import librosa

        word_pairs = clean_words_for_alignment(text)
        if not word_pairs or len(audio) < 800:
            return None
        orig_words = tuple(word for word, _ in word_pairs)
        fa_words = [token for _, token in word_pairs]

        wav_tensor = self._torch.from_numpy(audio).unsqueeze(0).to(self.device)
        if self._use_fp16:
            wav_tensor = wav_tensor.half()

        with self._torch.no_grad():
            emission, _ = self._fa_model(wav_tensor)
            emission_f32 = emission[0].float().cpu()
            try:
                spans = self._fa_aligner(emission_f32, self._fa_tokenizer(fa_words))
            except (RuntimeError, ValueError, IndexError):
                return None
            if len(spans) != len(fa_words):
                return None
            total_sec = len(audio) / 16000.0
            fa_spf = total_sec / max(1, emission_f32.shape[0])

            wavlm_out = self._wavlm(wav_tensor, output_hidden_states=True)
            # Middle layers (4..8) preserve pitch, loudness, and duration cues best.
            hidden_mid = (
                self._torch.stack(wavlm_out.hidden_states[4:9], dim=0)
                .mean(dim=0)[0]
                .float()
                .cpu()
                .numpy()
            )
            wavlm_spf = total_sec / max(1, hidden_mid.shape[0])

        hop = 160
        f0 = librosa.yin(
            audio, fmin=65, fmax=420, sr=16000, frame_length=1024, hop_length=hop
        )
        rms = librosa.feature.rms(y=audio, frame_length=1024, hop_length=hop)[0]
        rms_db = 20.0 * np.log10(np.maximum(rms, 1e-6))
        rms_med = float(np.median(rms_db))
        voiced = (rms_db > rms_med - 18.0) & (f0 > 70.0) & (f0 < 380.0)
        f0_med = float(np.median(f0[voiced])) if voiced.sum() >= 3 else 130.0
        f0_st = 12.0 * np.log2(np.maximum(f0, 1.0) / f0_med)
        rms_rel = rms_db - rms_med

        word_times = [
            (
                span[0].start * fa_spf,
                max(span[0].start * fa_spf + 0.02, span[-1].end * fa_spf),
            )
            for span in spans
        ]
        durs = [end - start for start, end in word_times]
        sec_per_char = [
            dur / max(1, len(tok)) for dur, tok in zip(durs, fa_words, strict=True)
        ]
        med_spc = float(np.median(sec_per_char)) if sec_per_char else 0.06

        utt_mean = hidden_mid.mean(axis=0)
        word_count = len(orig_words)
        word_embs = []
        f0_mean, f0_max, f0_min, f0_range, f0_slope, f0_vf = [], [], [], [], [], []
        rms_mean, rms_max = [], []
        n_ac = len(f0)

        for start, end in word_times:
            w0 = max(0, min(hidden_mid.shape[0] - 1, round(start / wavlm_spf)))
            w1 = max(w0 + 1, min(hidden_mid.shape[0], round(end / wavlm_spf)))
            word_embs.append(hidden_mid[w0:w1].mean(axis=0))

            a0 = max(0, min(n_ac - 1, round(start * 100)))
            a1 = max(a0 + 1, min(n_ac, round(end * 100)))
            vm = voiced[a0:a1]
            rs = rms_rel[a0:a1]
            rms_mean.append(float(np.mean(rs)))
            rms_max.append(float(np.max(rs)))
            f0_vf.append(float(np.mean(vm)))
            if vm.sum() >= 2:
                vals = f0_st[a0:a1][vm]
                idx_v = np.where(vm)[0].astype(np.float32) * 0.01
                slope = (
                    float(np.polyfit(idx_v, vals, 1)[0])
                    if (idx_v[-1] - idx_v[0]) > 1e-3
                    else 0.0
                )
                f0_mean.append(float(np.mean(vals)))
                f0_max.append(float(np.max(vals)))
                f0_min.append(float(np.min(vals)))
                f0_range.append(float(np.max(vals) - np.min(vals)))
                f0_slope.append(float(np.clip(slope, -40.0, 40.0)))
            elif vm.sum() == 1:
                val = float(f0_st[a0:a1][vm][0])
                f0_mean.append(val)
                f0_max.append(val)
                f0_min.append(val)
                f0_range.append(0.0)
                f0_slope.append(0.0)
            else:
                f0_mean.append(0.0)
                f0_max.append(0.0)
                f0_min.append(0.0)
                f0_range.append(0.0)
                f0_slope.append(0.0)

        emb_matrix = np.stack(word_embs, axis=0)
        ac = np.zeros((word_count, 18), dtype=np.float32)
        wl = np.zeros((word_count, 1536), dtype=np.float32)

        for i in range(word_count):
            prev_f0 = f0_mean[i - 1] if i > 0 else f0_mean[i]
            next_f0 = f0_mean[i + 1] if i + 1 < word_count else f0_mean[i]
            prev_rms = rms_mean[i - 1] if i > 0 else rms_mean[i]
            next_rms = rms_mean[i + 1] if i + 1 < word_count else rms_mean[i]
            pause_before = (
                min(0.5, max(0.0, word_times[i][0] - word_times[i - 1][1]))
                if i > 0
                else 0.0
            )
            pause_after = (
                min(0.5, max(0.0, word_times[i + 1][0] - word_times[i][1]))
                if i + 1 < word_count
                else 0.0
            )
            ac[i] = [
                f0_mean[i],
                f0_max[i],
                f0_min[i],
                f0_range[i],
                f0_slope[i],
                f0_mean[i] - prev_f0,
                f0_mean[i] - next_f0,
                f0_vf[i],
                rms_mean[i],
                rms_max[i],
                rms_mean[i] - prev_rms,
                rms_mean[i] - next_rms,
                durs[i],
                math.log(max(sec_per_char[i], 1e-3) / max(med_spc, 1e-3)),
                pause_before,
                pause_after,
                i / max(1, word_count - 1),
                1.0 if fa_words[i] in FUNCTION_WORDS else 0.0,
            ]
            neighbor = 0.5 * (
                emb_matrix[max(0, i - 1)] + emb_matrix[min(word_count - 1, i + 1)]
            )
            wl[i, :768] = emb_matrix[i] - utt_mean
            wl[i, 768:] = emb_matrix[i] - neighbor

        ai_end = min(n_ac, max(1, round(word_times[-1][1] * 100)))
        ai_tail = max(0, ai_end - 35)
        tail_mask = voiced[ai_tail:ai_end]
        if tail_mask.sum() >= 3:
            tail_vals = f0_st[ai_tail:ai_end][tail_mask]
            tail_idx = np.where(tail_mask)[0].astype(np.float32) * 0.01
            tail_slope = (
                float(np.clip(np.polyfit(tail_idx, tail_vals, 1)[0], -50.0, 50.0))
                if (tail_idx[-1] - tail_idx[0]) > 1e-3
                else 0.0
            )
            tail_end_f0 = float(np.mean(tail_vals[-min(5, len(tail_vals)) :]))
            tail_start_f0 = float(np.mean(tail_vals[: min(5, len(tail_vals))]))
            tail_rise = tail_end_f0 - tail_start_f0
            tail_max = float(np.max(tail_vals))
        else:
            tail_slope = tail_end_f0 = tail_rise = tail_max = 0.0

        split_idx = max(1, int(ai_end * 0.67))
        v_early = voiced[:split_idx]
        v_late = voiced[split_idx:ai_end]
        late_minus_early = (
            float(np.mean(f0_st[split_idx:ai_end][v_late]))
            if v_late.sum() >= 2
            else 0.0
        ) - (float(np.mean(f0_st[:split_idx][v_early])) if v_early.sum() >= 2 else 0.0)

        inton = np.array(
            [
                tail_slope,
                tail_rise,
                tail_end_f0,
                tail_max,
                late_minus_early,
                f0_slope[-1],
                f0_mean[-1],
                f0_max[-1],
                f0_mean[-1] - (f0_mean[-2] if word_count >= 2 else f0_mean[-1]),
                rms_mean[-1],
            ],
            dtype=np.float32,
        )

        return ExtractedProsodyFeatures(
            words=orig_words,
            word_features=np.concatenate([ac, wl], axis=1),
            intonation_features=inton,
        )
