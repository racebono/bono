//! SenseVoiceSmall (INT8 ONNX): fast non-autoregressive CPU speech recognition for East Asian
//! languages (`ja`, `zh`, `ko`) and English (`en`), with native language identification.

use super::{Deletion, ModelFiles};
use crate::{Download, DownloadDigest, arrstr, config::ArrayStr, synthesizer, synthesizer::phonemizer};
use anyhow::{Context, bail};
use camino::{Utf8Path, Utf8PathBuf};
use ort::{
    session::{Session, builder::AutoDevicePolicy},
    value::Tensor,
};
use rustfft::{FftPlanner, num_complex::Complex};
use std::{
    f32::consts::PI,
    num::NonZeroUsize,
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex},
};
use tokio::runtime::Handle;

/// The model's name, as the menu and the setup guide show it.
pub const NAME: &str = "SenseVoiceSmall";

/// What the model's files take, in bytes.
pub const SIZE: u64 = 239_549_735;

const FOLDER: &str = "sensevoice/sensevoice-small-int8";

/// SenseVoiceSmall by FunAudioLLM (FunASR Model License 1.1), INT8 ONNX export by k2-fsa/sherpa-onnx.
const URL: &str = "https://huggingface.co/csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/2365baeacb507f821a0c8120fcee3d484dba7a07/";

struct File {
    name: &'static str,
    local: &'static str,
    size: u64,
    sha256: &'static str,
}

const FILES: [File; 2] = [
    File {
        name: "model.int8.onnx",
        local: "model.int8.onnx",
        size: 239_233_841,
        sha256: "c71f0ce00bec95b07744e116345e33d8cbbe08cef896382cf907bf4b51a2cd51",
    },
    File {
        name: "tokens.txt",
        local: "tokens.txt",
        size: 315_894,
        sha256: "f449eb28dc567533d7fa59be34e2abca8784f771850c78a47fb731a31429a1dc",
    },
];

/// The model's files, and their downloads.
pub struct Files {
    folder: Utf8PathBuf,
    files: [File; 2],
    /// `None` for those that were on disk when the downloads started
    downloads: Option<[Option<Download>; 2]>,
    deletion: Deletion,
}

impl Files {
    pub fn new(pref_path: &Utf8Path) -> Self {
        Self::with(pref_path, FILES)
    }

    fn with(pref_path: &Utf8Path, files: [File; 2]) -> Self {
        Self {
            folder: pref_path.join(FOLDER),
            files,
            downloads: None,
            deletion: Deletion::default(),
        }
    }

    pub fn folder(&self) -> &Utf8Path {
        &self.folder
    }

    pub fn paths(&self) -> [Utf8PathBuf; 2] {
        (self.files)
            .each_ref()
            .map(|file| self.folder.join(file.local))
    }

    /// Whether all files are on disk, as of the last check: `None` until checked.
    pub fn on_disk(&self, files: &ModelFiles) -> Option<bool> {
        let [a, b] = self.paths().map(|path| files.checked(&path));
        Some(a? && b?)
    }

    /// Like [`Self::on_disk`], as the menu shows it: also `None` while being deleted.
    pub fn shown_on_disk(&mut self, rt: &Handle, files: &ModelFiles) -> Option<bool> {
        let [a, b] = self.paths().map(|path| files.found(&path));
        let found = match (a, b) {
            (Some(a), Some(b)) => Some((a.0 && b.0, a.1.min(b.1))),
            _ => None,
        };
        self.deletion.on_disk(rt, found)
    }

    pub fn stop_downloads(&mut self) {
        self.downloads = None;
    }

    pub fn delete(&mut self) {
        self.downloads = None;
        let paths = self.paths().map(Utf8PathBuf::into_std_path_buf);
        self.deletion.start(phonemizer::stop, paths.into());
    }

    pub fn deleting(&self) -> bool {
        self.deletion.pending()
    }

    pub fn deletion_running(&self) -> bool {
        self.deletion.running()
    }

    pub fn progress(&self) -> Option<f64> {
        let downloads = self.downloads.as_ref()?;
        if self.failed() || downloads.iter().flatten().all(Download::finished) {
            return None;
        }
        let downloaded = (downloads.iter().zip(&self.files))
            .map(|(download, file)| {
                download.as_ref().map_or(1.0, Download::progress) * file.size as f64
            })
            .sum::<f64>();
        let total = self.files.iter().map(|file| file.size).sum::<u64>();
        Some(downloaded / total.max(1) as f64)
    }

    pub fn failed(&self) -> bool {
        (self.downloads.iter().flatten().flatten()).any(Download::failed)
    }

    pub fn start_download(&mut self, client: &reqwest::Client, files: &ModelFiles) {
        self.start(client, files, |_| URL.to_owned());
    }

    fn start(
        &mut self,
        client: &reqwest::Client,
        files: &ModelFiles,
        url: impl Fn(usize) -> String,
    ) {
        if self.progress().is_some() {
            return;
        }
        let paths = self.paths();
        let mut downloads = self.downloads.take().unwrap_or_default();
        self.downloads = Some(std::array::from_fn(|i| {
            let file = &self.files[i];
            if let Some(download) =
                downloads[i].take_if(|download| !download.failed() && !download.finished())
            {
                return Some(download);
            }
            (files.checked(&paths[i]) != Some(true)).then(|| {
                Download::new(
                    client.get(format!("{}{}", url(i), file.name)),
                    paths[i].as_std_path().to_path_buf(),
                    Some(file.size),
                    Some(DownloadDigest::Sha256(file.sha256.to_owned())),
                )
            })
        }));
    }
}

/// What SenseVoiceSmall heard: cleaned text and the detected two-letter language code (if any).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcript {
    pub text: String,
    pub lang: Option<ArrayStr<2>>,
}

const MAX_THREADS: usize = 4;
const SAMPLE_RATE: f32 = 16_000.0;
const FRAME_LENGTH: usize = 400; // 25 ms at 16 kHz
const FRAME_SHIFT: usize = 160; // 10 ms at 16 kHz
const FFT_SIZE: usize = 512;
const NUM_MEL_BINS: usize = 80;
const LOW_FREQ: f32 = 20.0;
const HIGH_FREQ: f32 = SAMPLE_RATE * 0.5;
const PREEMPH: f32 = 0.97;

struct MetaData {
    blank_id: usize,
    window_size: usize,
    window_shift: usize,
    normalize_samples: i32,
    with_itn_id: i32,
    lang_auto: i32,
    lang_zh: i32,
    lang_en: i32,
    lang_ja: i32,
    lang_ko: i32,
    neg_mean: Vec<f32>,
    inv_stddev: Vec<f32>,
}

struct LoadedSession {
    session: Session,
    input_names: [String; 4],
    meta: MetaData,
    tokens: Vec<String>,
    fbank: FbankExtractor,
}

/// The loaded SenseVoiceSmall model, shared across workers (one recording at a time).
/// Everything blocks, so it is only used on background workers.
pub struct SenseVoice {
    dir: Utf8PathBuf,
    threads: NonZeroUsize,
    model: Mutex<LoadedSession>,
}

impl SenseVoice {
    pub fn load(dir: &Utf8Path, threads: NonZeroUsize) -> anyhow::Result<Self> {
        let model = std::panic::catch_unwind(AssertUnwindSafe(|| Self::open(dir, threads)))
            .map_err(panicked)??;
        Ok(Self {
            dir: dir.to_owned(),
            threads,
            model: Mutex::new(model),
        })
    }

    fn open(dir: &Utf8Path, threads: NonZeroUsize) -> anyhow::Result<LoadedSession> {
        let model_path = dir.join(FILES[0].local);
        let tokens_path = dir.join(FILES[1].local);
        if !model_path.is_file() {
            bail!("Missing SenseVoice model file '{model_path}'");
        }
        let tokens = parse_tokens(
            &std::fs::read_to_string(&tokens_path)
                .with_context(|| format!("Error reading SenseVoice tokens '{tokens_path}'"))?,
        )?;

        let session = open_session(&model_path, threads)
            .with_context(|| format!("Error loading SenseVoice model '{model_path}'"))?;

        let inputs = session.inputs();
        if inputs.len() < 4 {
            bail!(
                "Unexpected SenseVoice ONNX input count: expected 4, got {}",
                inputs.len()
            );
        }
        let input_names = std::array::from_fn(|i| inputs[i].name().to_owned());
        let meta = read_metadata(&session)?;
        let expected_dim = NUM_MEL_BINS * meta.window_size;
        if meta.neg_mean.len() != expected_dim || meta.inv_stddev.len() != expected_dim {
            bail!(
                "Invalid SenseVoice CMVN metadata length: expected {expected_dim}, got ({}, {})",
                meta.neg_mean.len(),
                meta.inv_stddev.len()
            );
        }

        Ok(LoadedSession {
            session,
            input_names,
            meta,
            tokens,
            fbank: FbankExtractor::new(),
        })
    }

    /// Transcribes a second of silence so ONNX Runtime finishes its first-run initialization
    /// before the first question.
    pub fn warm_up(&self) -> anyhow::Result<()> {
        self.transcribe(&[0.0; 16_000], None)?;
        Ok(())
    }

    /// Transcribes `samples` (16 kHz mono f32). `hint` pins the language (`Some("ja")`, etc.) or
    /// lets SenseVoice detect automatically (`None`).
    pub fn transcribe(
        &self,
        samples: &[f32],
        hint: Option<ArrayStr<2>>,
    ) -> anyhow::Result<Transcript> {
        std::panic::catch_unwind(AssertUnwindSafe(|| self.hear(samples, hint))).map_err(panicked)?
    }

    fn hear(&self, samples: &[f32], hint: Option<ArrayStr<2>>) -> anyhow::Result<Transcript> {
        let mut model = match self.model.lock() {
            Ok(model) => model,
            Err(poisoned) => {
                let mut model = poisoned.into_inner();
                *model = Self::open(&self.dir, self.threads)?;
                self.model.clear_poison();
                model
            }
        };

        let LoadedSession {
            session,
            input_names,
            meta,
            tokens,
            fbank,
        } = &mut *model;

        let frames = fbank.extract(samples, meta.normalize_samples);
        if frames.is_empty() {
            return Ok(Transcript {
                text: String::new(),
                lang: hint,
            });
        }

        let (t_lfr, features) = apply_lfr_cmvn(
            &frames,
            meta.window_size,
            meta.window_shift,
            &meta.neg_mean,
            &meta.inv_stddev,
        );
        if t_lfr == 0 {
            return Ok(Transcript {
                text: String::new(),
                lang: hint,
            });
        }

        let feat_dim = NUM_MEL_BINS * meta.window_size;
        let lang_id = match hint.as_deref() {
            Some("zh") => meta.lang_zh,
            Some("en") => meta.lang_en,
            Some("ja") => meta.lang_ja,
            Some("ko") => meta.lang_ko,
            _ => meta.lang_auto,
        };
        let t_lfr_i32 = i32::try_from(t_lfr).context("Audio recording too long for SenseVoice")?;

        let x = Tensor::from_array(([1, t_lfr, feat_dim], features))?;
        let x_len = Tensor::from_array(([1], vec![t_lfr_i32]))?;
        let language = Tensor::from_array(([1], vec![lang_id]))?;
        let text_norm = Tensor::from_array(([1], vec![meta.with_itn_id]))?;

        let inputs = ort::inputs![
            input_names[0].as_str() => x,
            input_names[1].as_str() => x_len,
            input_names[2].as_str() => language,
            input_names[3].as_str() => text_norm,
        ];

        let blank_id = meta.blank_id;
        let outputs = session.run(inputs)?;
        let (shape, logits) = outputs[0].try_extract_tensor::<f32>()?;
        if shape.len() != 3 || shape[0] < 1 || shape[1] <= 0 || shape[2] <= 0 {
            bail!("Unexpected SenseVoice logits shape: {shape:?}");
        }
        let steps = shape[1] as usize;
        let vocab = shape[2] as usize;
        let mut ids = Vec::with_capacity(steps);
        for t in 0..steps {
            let row = &logits[t * vocab..(t + 1) * vocab];
            let best = row
                .iter()
                .enumerate()
                .max_by(|(_, a), (_, b)| a.total_cmp(b))
                .map_or(blank_id, |(idx, _)| idx);
            ids.push(best);
        }

        let mut transcript = decode_ctc(&ids, blank_id, tokens);
        if transcript.lang.is_none() {
            transcript.lang = hint;
        }
        Ok(transcript)
    }
}

fn open_session(model_path: &Utf8Path, threads: NonZeroUsize) -> ort::Result<Session> {
    Session::builder(synthesizer::environment()?)?
        .with_auto_device(AutoDevicePolicy::PreferCPU)?
        .with_intra_threads(threads.get().min(MAX_THREADS))?
        .with_intra_op_spinning(false)?
        .commit_from_file(model_path)
}

fn read_metadata(session: &Session) -> anyhow::Result<MetaData> {
    let meta = session
        .metadata()
        .context("Error reading SenseVoice ONNX metadata")?;
    let get_i32 = |key: &str, default: i32| -> i32 {
        meta.custom(key)
            .and_then(|value| value.trim().parse::<i32>().ok())
            .unwrap_or(default)
    };
    let get_floats = |key: &str| -> anyhow::Result<Vec<f32>> {
        let raw = meta
            .custom(key)
            .with_context(|| format!("Missing SenseVoice ONNX metadata '{key}'"))?;
        raw.split(',')
            .map(|item| {
                item.trim()
                    .parse::<f32>()
                    .with_context(|| format!("Invalid float in SenseVoice metadata '{key}'"))
            })
            .collect()
    };

    Ok(MetaData {
        blank_id: get_i32("blank_id", 0).max(0) as usize,
        window_size: get_i32("lfr_window_size", 7).max(1) as usize,
        window_shift: get_i32("lfr_window_shift", 6).max(1) as usize,
        normalize_samples: get_i32("normalize_samples", 0),
        with_itn_id: get_i32("with_itn", 14),
        lang_auto: get_i32("lang_auto", 0),
        lang_zh: get_i32("lang_zh", 3),
        lang_en: get_i32("lang_en", 4),
        lang_ja: get_i32("lang_ja", 11),
        lang_ko: get_i32("lang_ko", 12),
        neg_mean: get_floats("neg_mean")?,
        inv_stddev: get_floats("inv_stddev")?,
    })
}

fn parse_tokens(contents: &str) -> anyhow::Result<Vec<String>> {
    let mut entries = Vec::new();
    let mut max_id = 0usize;
    for line in contents.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let Some((token, id)) = line.rsplit_once(' ') else {
            continue;
        };
        let id = id
            .trim()
            .parse::<usize>()
            .with_context(|| format!("Invalid token ID in SenseVoice tokens.txt: '{line}'"))?;
        max_id = max_id.max(id);
        entries.push((id, token.to_owned()));
    }
    if entries.is_empty() {
        bail!("SenseVoice tokens.txt is empty");
    }
    let mut tokens = vec![String::new(); max_id + 1];
    for (id, token) in entries {
        tokens[id] = token;
    }
    Ok(tokens)
}

/// Kaldi-compatible 80-bin log-mel filterbank extractor (16 kHz, 25 ms Hamming window,
/// 10 ms shift, snip_edges=true, DC removal, pre-emphasis 0.97).
struct FbankExtractor {
    window: [f32; FRAME_LENGTH],
    mel_filters: Vec<Vec<(usize, f32)>>,
    fft: Arc<dyn rustfft::Fft<f32>>,
}

impl FbankExtractor {
    fn new() -> Self {
        let mut window = [0.0f32; FRAME_LENGTH];
        let denom = (FRAME_LENGTH - 1) as f32;
        for (i, w) in window.iter_mut().enumerate() {
            *w = 0.54 - 0.46 * (2.0 * PI * i as f32 / denom).cos();
        }

        let mel_low = hz_to_mel(LOW_FREQ);
        let mel_high = hz_to_mel(HIGH_FREQ);
        let mel_delta = (mel_high - mel_low) / (NUM_MEL_BINS + 1) as f32;
        let fft_bin_width = SAMPLE_RATE / FFT_SIZE as f32;
        let num_fft_bins = FFT_SIZE / 2;

        let mut mel_filters = Vec::with_capacity(NUM_MEL_BINS);
        for bin in 0..NUM_MEL_BINS {
            let left_mel = mel_low + bin as f32 * mel_delta;
            let center_mel = mel_low + (bin + 1) as f32 * mel_delta;
            let right_mel = mel_low + (bin + 2) as f32 * mel_delta;
            let mut weights = Vec::new();
            for k in 0..num_fft_bins {
                let mel = hz_to_mel(fft_bin_width * k as f32);
                let up = (mel - left_mel) / (center_mel - left_mel);
                let down = (right_mel - mel) / (right_mel - center_mel);
                let weight = up.min(down);
                if weight > 0.0 {
                    weights.push((k, weight));
                }
            }
            mel_filters.push(weights);
        }

        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);

        Self {
            window,
            mel_filters,
            fft,
        }
    }

    fn extract(&self, samples: &[f32], normalize_samples: i32) -> Vec<[f32; NUM_MEL_BINS]> {
        if samples.len() < FRAME_LENGTH {
            return Vec::new();
        }
        let scale = if normalize_samples == 0 { 32768.0 } else { 1.0 };
        let num_frames = 1 + (samples.len() - FRAME_LENGTH) / FRAME_SHIFT;
        let mut frames = Vec::with_capacity(num_frames);
        let mut raw = [0.0f32; FRAME_LENGTH];
        let mut buf = vec![Complex::new(0.0f32, 0.0f32); FFT_SIZE];
        let mut power = [0.0f32; FFT_SIZE / 2];

        for frame_idx in 0..num_frames {
            let offset = frame_idx * FRAME_SHIFT;
            let slice = &samples[offset..offset + FRAME_LENGTH];

            let mut sum = 0.0f32;
            for (dst, &s) in raw.iter_mut().zip(slice) {
                let scaled = s * scale;
                *dst = scaled;
                sum += scaled;
            }
            let mean = sum / FRAME_LENGTH as f32;
            for s in &mut raw {
                *s -= mean;
            }

            // Pre-emphasis + Hamming window into zero-padded 512-point FFT buffer
            for (i, slot) in buf.iter_mut().enumerate() {
                if i < FRAME_LENGTH {
                    let prev = if i == 0 { raw[0] } else { raw[i - 1] };
                    let pre = raw[i] - PREEMPH * prev;
                    *slot = Complex::new(pre * self.window[i], 0.0);
                } else {
                    *slot = Complex::new(0.0, 0.0);
                }
            }

            self.fft.process(&mut buf);
            for (p, c) in power.iter_mut().zip(buf.iter()) {
                *p = c.re * c.re + c.im * c.im;
            }

            let mut mel_frame = [0.0f32; NUM_MEL_BINS];
            for (dst, weights) in mel_frame.iter_mut().zip(&self.mel_filters) {
                let mut energy = 0.0f32;
                for &(k, w) in weights {
                    energy += power[k] * w;
                }
                *dst = energy.max(f32::EPSILON).ln();
            }
            frames.push(mel_frame);
        }

        frames
    }
}

fn hz_to_mel(hz: f32) -> f32 {
    1127.0 * (1.0 + hz / 700.0).ln()
}

/// Low Frame Rate stacking + CMVN matching `sherpa-onnx/csrc/lfr.cc`.
fn apply_lfr_cmvn(
    frames: &[[f32; NUM_MEL_BINS]],
    window_size: usize,
    window_shift: usize,
    neg_mean: &[f32],
    inv_stddev: &[f32],
) -> (usize, Vec<f32>) {
    if frames.is_empty() || window_size == 0 || window_shift == 0 {
        return (0, Vec::new());
    }
    let input_frames = frames.len();
    let output_frames = 1 + (input_frames - 1) / window_shift;
    let feat_dim = NUM_MEL_BINS * window_size;
    let left_context = (window_size - 1) / 2;
    let mut output = Vec::with_capacity(output_frames * feat_dim);

    for i in 0..output_frames {
        let center_frame = i * window_shift;
        let left_padding = left_context.saturating_sub(center_frame);
        let first_input_frame = center_frame.saturating_sub(left_context);
        let max_offset = input_frames - 1 - first_input_frame;

        for j in 0..window_size {
            let input_frame = if j >= left_padding {
                let offset = j - left_padding;
                if offset > max_offset {
                    input_frames - 1
                } else {
                    first_input_frame + offset
                }
            } else {
                0
            };

            let base = j * NUM_MEL_BINS;
            for (k, &val) in frames[input_frame].iter().enumerate() {
                let col = base + k;
                output.push((val + neg_mean[col]) * inv_stddev[col]);
            }
        }
    }

    (output_frames, output)
}

/// Decodes greedy CTC token IDs, extracts SenseVoice's leading language tag (mapping `yue` -> `zh`),
/// strips all `<|...|>` metadata tags, and detokenizes SentencePiece `▁` markers.
fn decode_ctc(token_ids: &[usize], blank_id: usize, tokens: &[String]) -> Transcript {
    let mut prev = None;
    let mut lang = None;
    let mut raw_text = String::new();

    for &id in token_ids {
        if prev == Some(id) {
            continue;
        }
        prev = Some(id);
        if id == blank_id {
            continue;
        }
        let Some(token) = tokens.get(id) else {
            continue;
        };
        if let Some(tag) = token.strip_prefix("<|").and_then(|s| s.strip_suffix("|>")) {
            if lang.is_none() {
                lang = match tag {
                    "en" => Some(arrstr!("en")),
                    "ja" => Some(arrstr!("ja")),
                    "ko" => Some(arrstr!("ko")),
                    "zh" | "yue" => Some(arrstr!("zh")),
                    _ => None,
                };
            }
            continue;
        }
        raw_text.push_str(token);
    }

    let cleaned = raw_text.replace('\u{2581}', " ");
    let text = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    Transcript { text, lang }
}

fn panicked(panic: Box<dyn std::any::Any + Send>) -> anyhow::Error {
    let message = (panic.downcast_ref::<&str>().map(|message| message.to_string()))
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_default();
    anyhow::anyhow!("SenseVoiceSmall panicked: {message}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const FOUR: NonZeroUsize = NonZeroUsize::new(4).unwrap();
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    const SMALL: [File; 2] = [
        File {
            name: "a",
            local: "a",
            size: 3,
            sha256: ABC,
        },
        File {
            name: "b",
            local: "b",
            size: 3,
            sha256: ABC,
        },
    ];

    fn serve(bodies: Vec<&'static [u8]>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut paths = Vec::new();
            for body in bodies {
                let (socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(socket);
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    reader.read_line(&mut request).unwrap();
                }
                paths.push(request.split(' ').nth(1).unwrap().to_owned());
                let mut socket = reader.into_inner();
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                socket.write_all(body).unwrap();
            }
            paths
        });
        (format!("http://{address}/"), server)
    }

    async fn until(mut done: impl FnMut() -> bool) {
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while !done() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn sizes_add_up() {
        assert_eq!(FILES.iter().map(|file| file.size).sum::<u64>(), SIZE);
    }

    #[test]
    fn a_folder_without_the_model_does_not_load() {
        let dir = tempfile::tempdir().unwrap();
        assert!(SenseVoice::load(Utf8Path::from_path(dir.path()).unwrap(), FOUR).is_err());
    }

    #[test]
    fn extract_fbank_handles_short_and_normal_audio() {
        let extractor = FbankExtractor::new();
        assert!(extractor.extract(&[0.0; 100], 0).is_empty());
        // 1 second (16000 samples): 1 + (16000 - 400) / 160 = 98 frames
        let frames = extractor.extract(&vec![0.01; 16_000], 0);
        assert_eq!(frames.len(), 98);
        assert!(frames.iter().flatten().all(|v| v.is_finite()));
    }

    #[test]
    fn lfr_and_cmvn_handles_short_and_normal_frames() {
        let frames: Vec<[f32; 80]> = (0..10).map(|i| [i as f32; 80]).collect();
        let neg_mean = vec![0.0; 560];
        let inv_stddev = vec![1.0; 560];
        let (t_lfr, data) = apply_lfr_cmvn(&frames, 7, 6, &neg_mean, &inv_stddev);
        assert_eq!(t_lfr, 2);
        assert_eq!(data.len(), 2 * 560);
        // Frame 0 centered at 0 with left_context=3 -> [0, 0, 0, 0, 1, 2, 3]
        assert_eq!(data[0], 0.0);
        assert_eq!(data[4 * 80], 1.0);
        assert_eq!(data[6 * 80], 3.0);

        let (t_short, short_data) = apply_lfr_cmvn(&[[1.0; 80]], 7, 6, &neg_mean, &inv_stddev);
        assert_eq!(t_short, 1);
        assert_eq!(short_data.len(), 560);
        assert_eq!(
            apply_lfr_cmvn(&[], 7, 6, &neg_mean, &inv_stddev),
            (0, Vec::new())
        );
    }

    #[test]
    fn decodes_ctc_strips_tags_and_maps_cantonese_to_zh() {
        let tokens = vec![
            "<blk>",
            "<|ja|>",
            "<|yue|>",
            "<|NEUTRAL|>",
            "<|Speech|>",
            "<|withitn|>",
            "▁燃",
            "料",
            "は",
            "あ",
            "と",
            "▁hi",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        let out = decode_ctc(&[1, 1, 0, 3, 4, 5, 6, 6, 0, 7, 8, 9, 10], 0, &tokens);
        assert_eq!(out.lang, Some(arrstr!("ja")));
        assert_eq!(out.text, "燃料はあと");

        let yue = decode_ctc(&[2, 3, 4, 5, 11], 0, &tokens);
        assert_eq!(yue.lang, Some(arrstr!("zh")));
        assert_eq!(yue.text, "hi");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn both_files_make_it_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::new(Utf8Path::from_path(dir.path()).unwrap());
        let on_disk = ModelFiles::new();
        assert_eq!(files.on_disk(&on_disk), None);
        std::fs::create_dir_all(files.folder()).unwrap();
        until(|| files.on_disk(&on_disk) == Some(false)).await;
        let [a, b] = files.paths();
        std::fs::write(a, "").unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        assert_eq!(files.on_disk(&on_disk), Some(false));
        std::fs::write(b, "").unwrap();
        until(|| files.on_disk(&on_disk) == Some(true)).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_that_fails_its_hash_is_downloaded_again() {
        let dir = tempfile::tempdir().unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let on_disk = ModelFiles::new();
        let mut files = Files::with(Utf8Path::from_path(dir.path()).unwrap(), SMALL);

        let servers = [b"abc", b"xyz"].map(|body| serve(vec![body.as_slice()]));
        until(|| files.on_disk(&on_disk) == Some(false)).await;
        files.start(&client, &on_disk, |i| servers[i].0.clone());
        until(|| files.failed()).await;
        assert_eq!(files.progress(), None);
        assert!(!files.paths()[1].exists());
        until(|| files.paths()[0].exists()).await;
        until(|| on_disk.checked(&files.paths()[0]) == Some(true)).await;

        let (url, server) = serve(vec![b"abc"]);
        files.start(&client, &on_disk, |_| url.clone());
        until(|| files.on_disk(&on_disk) == Some(true)).await;
        assert!(!files.failed());
        assert_eq!(server.join().unwrap(), ["/b"]);
    }

    /// Needs `BONO_SENSEVOICE` (model folder) and `BONO_VOICE_EN`/`_JA` (Piper voices).
    #[test]
    #[ignore]
    fn hears_japanese_and_english() {
        let dir = std::env::var("BONO_SENSEVOICE").unwrap();
        let sv = SenseVoice::load(Utf8Path::new(&dir), FOUR).unwrap();
        let en_samples = super::super::parakeet::tests::spoken(
            "BONO_VOICE_EN",
            "How much fuel do I have left?",
        );
        let en = sv.transcribe(&en_samples, None).unwrap();
        assert_eq!(en.lang, Some(arrstr!("en")));
        assert!(en.text.to_lowercase().contains("fuel"), "{en:?}");

        let ja_samples = super::super::parakeet::tests::spoken(
            "BONO_VOICE_JA",
            "燃料はあと何周ありますか？",
        );
        let ja = sv.transcribe(&ja_samples, None).unwrap();
        assert_eq!(ja.lang, Some(arrstr!("ja")));
        assert!(!ja.text.is_empty(), "{ja:?}");
    }

    /// Needs `BONO_SENSEVOICE` (model folder).
    #[test]
    #[ignore]
    fn silence_is_nothing() {
        let dir = std::env::var("BONO_SENSEVOICE").unwrap();
        let sv = SenseVoice::load(Utf8Path::new(&dir), FOUR).unwrap();
        assert_eq!(sv.transcribe(&[0.0; 16_000], None).unwrap().text, "");
    }

    /// Needs `BONO_SENSEVOICE` (model folder).
    #[test]
    #[ignore]
    fn warm_up_runs_without_error() {
        let dir = std::env::var("BONO_SENSEVOICE").unwrap();
        let sv = SenseVoice::load(Utf8Path::new(&dir), FOUR).unwrap();
        sv.warm_up().unwrap();
    }
}
