//! Мел-фронтенд GigaAM: периодическое окно Ханна 320, RFFT на 320 точек без
//! центрирования, мощность, фильтрбанк [161, 64], порог 1e-9 и натуральный
//! логарифм.
//!
//! Фронтенд держит хвост, которому не хватило целого окна: пакеты звука можно
//! подавать любыми, границы кадров от этого не меняются. Считает во float32 —
//! как эталон `scripts/speech/gigaam_ref.py`.

use std::sync::Arc;

use realfft::num_complex::Complex32;
use realfft::{RealFftPlanner, RealToComplex};

/// Частота звука пакета; мел и графы ждут именно её.
pub const SAMPLE_RATE: usize = 16_000;
/// Длина окна и FFT.
pub const N_FFT: usize = 320;
/// Шаг между кадрами.
pub const HOP: usize = 160;
/// Число мел-каналов.
pub const N_MELS: usize = 64;
/// Частотных бинов у RFFT: 161.
pub const BINS: usize = N_FFT / 2 + 1;
/// Порог мел-энергии перед логарифмом.
pub const FLOOR: f32 = 1e-9;

/// Мел-фронтенд с хвостом неполного окна.
pub struct MelFrontend {
    /// [BINS, N_MELS], строки — частотные бины.
    filterbank: Vec<f32>,
    window: Vec<f32>,
    fft: Arc<dyn RealToComplex<f32>>,
    spectrum: Vec<Complex32>,
    scratch: Vec<f32>,
    rest: Vec<i16>,
}

impl MelFrontend {
    /// Собрать фронтенд по фильтрбанку [161, 64] из пакета модели.
    pub fn new(filterbank: Vec<f32>) -> MelFrontend {
        assert_eq!(
            filterbank.len(),
            BINS * N_MELS,
            "mel filterbank must be {BINS}x{N_MELS} floats"
        );
        let window = (0..N_FFT)
            .map(|i| {
                let phase = 2.0 * std::f32::consts::PI * i as f32 / N_FFT as f32;
                0.5 - 0.5 * phase.cos()
            })
            .collect();
        let mut planner = RealFftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(N_FFT);
        MelFrontend {
            filterbank,
            window,
            fft,
            spectrum: vec![Complex32::new(0.0, 0.0); BINS],
            scratch: vec![0.0; N_FFT],
            rest: Vec::new(),
        }
    }

    /// Сколько полных кадров даст такое число отсчётов.
    pub fn frames_for(samples: usize) -> usize {
        if samples < N_FFT {
            0
        } else {
            (samples - N_FFT) / HOP + 1
        }
    }

    /// Забыть хвост: каждый полный проход начинается с начала звука.
    pub fn reset(&mut self) {
        self.rest.clear();
    }

    /// Отсчёты, которые ещё ждут целого окна.
    pub fn pending(&self) -> usize {
        self.rest.len()
    }

    /// Добавить звук и вернуть все полные кадры; неполное окно остаётся внутри.
    pub fn push(&mut self, pcm: &[i16]) -> Vec<[f32; N_MELS]> {
        self.rest.extend_from_slice(pcm);
        let frames = Self::frames_for(self.rest.len());
        let mut out = Vec::with_capacity(frames);
        for index in 0..frames {
            let start = index * HOP;
            for (slot, (sample, window)) in self.scratch.iter_mut().zip(
                self.rest[start..start + N_FFT]
                    .iter()
                    .zip(self.window.iter()),
            ) {
                *slot = (*sample as f32 / 32768.0) * window;
            }
            self.fft
                .process(&mut self.scratch, &mut self.spectrum)
                .expect("FFT buffers are sized for the plan");
            // Сумма по 161 бину копится во f64: последовательное сложение во
            // f32 уводит мел от numpy на 5e-5, а это уже переставляет округление
            // fp16 у границы и сдвигает кадр эмиссии.
            let mut mel = [0f64; N_MELS];
            for (bin, value) in self.spectrum.iter().enumerate() {
                let power = value.re * value.re + value.im * value.im;
                let row = &self.filterbank[bin * N_MELS..(bin + 1) * N_MELS];
                for (channel, weight) in mel.iter_mut().zip(row) {
                    *channel += f64::from(power) * f64::from(*weight);
                }
            }
            let mut frame = [0f32; N_MELS];
            for (slot, sum) in frame.iter_mut().zip(mel) {
                *slot = (sum as f32).max(FLOOR).ln();
            }
            out.push(frame);
        }
        if frames > 0 {
            // Соседние окна перекрываются на HOP отсчётов — их и оставляем.
            self.rest.drain(..frames * HOP);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PCM: &[u8] = include_bytes!("../../tests/fixtures/gigaam/synthetic.pcm");
    const MEL: &[u8] = include_bytes!("../../tests/fixtures/gigaam/synthetic.mel.f32");
    const META: &[u8] = include_bytes!("../../tests/fixtures/gigaam/synthetic.json");

    fn pcm() -> Vec<i16> {
        PCM.as_chunks::<2>()
            .0
            .iter()
            .map(|pair| i16::from_le_bytes(*pair))
            .collect()
    }

    /// Фильтрбанк пакета модели: [161, 64] float32 LE.
    ///
    /// В репозитории лежит только синтетический мел; сам фильтрбанк — часть
    /// пакета, поэтому тест идёт лишь при заданном каталоге пакета.
    fn filterbank() -> Option<Vec<f32>> {
        let dir = std::env::var_os("CANTERLOT_SPEECH_MODEL_DIR")?;
        let path = std::path::PathBuf::from(dir).join("mel_filterbank.f32");
        let bytes = std::fs::read(&path).expect("mel_filterbank.f32");
        Some(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|chunk| f32::from_le_bytes(*chunk))
                .collect(),
        )
    }

    #[test]
    fn frames_for_counts_complete_windows() {
        assert_eq!(MelFrontend::frames_for(0), 0);
        assert_eq!(MelFrontend::frames_for(319), 0);
        assert_eq!(MelFrontend::frames_for(320), 1);
        assert_eq!(MelFrontend::frames_for(479), 1);
        assert_eq!(MelFrontend::frames_for(5_280), 32);
        assert_eq!(MelFrontend::frames_for(5_279), 31);
    }

    #[test]
    fn mel_matches_fixture() {
        let Some(filterbank) = filterbank() else {
            eprintln!("skip: CANTERLOT_SPEECH_MODEL_DIR is not set, no filterbank");
            return;
        };
        let expected: Vec<f32> = MEL
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| f32::from_le_bytes(*chunk))
            .collect();
        let meta: serde_json::Value = serde_json::from_slice(META).unwrap();
        let frames = meta["mel_frames"].as_u64().unwrap() as usize;
        assert_eq!(expected.len(), frames * N_MELS);
        let mut frontend = MelFrontend::new(filterbank);
        let got = frontend.push(&pcm());
        assert_eq!(got.len(), frames);
        let mut worst: f32 = 0.0;
        for (index, frame) in got.iter().enumerate() {
            for (channel, value) in frame.iter().enumerate() {
                let want = expected[index * N_MELS + channel];
                worst = worst.max((value - want).abs());
            }
        }
        eprintln!("mel: {frames} frames, worst error {worst:.6}");
        assert!(worst <= 1e-3, "max abs error {worst}");
    }

    #[test]
    fn mel_is_packetization_invariant() {
        let Some(filterbank) = filterbank() else {
            eprintln!("skip: CANTERLOT_SPEECH_MODEL_DIR is not set, no filterbank");
            return;
        };
        let pcm = pcm();
        let whole = MelFrontend::new(filterbank.clone()).push(&pcm);
        for packet in [1usize, 160, 5_279, 5_280] {
            let mut frontend = MelFrontend::new(filterbank.clone());
            let mut got = Vec::new();
            for chunk in pcm.chunks(packet) {
                got.extend(frontend.push(chunk));
            }
            assert_eq!(got.len(), whole.len(), "packet {packet}");
            assert_eq!(got, whole, "packet {packet}");
        }
    }
}
