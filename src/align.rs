//! Выравнивание строк текста по звуку.
//!
//! Локально декодирует трек и считает громкость окнами по 25 мс. Тихие
//! участки отрезаются по краям строки, слова раскладываются только по
//! озвученным отрезкам (паузы внутри строки пропускаются), а начала слов
//! притягиваются к всплескам громкости. Это заметно точнее пропорционального
//! деления, но не отделяет вокал от инструментала: для этого нужна модель
//! распознавания, а она требует отдельной установки.

use std::io::{self, Cursor, Read, Seek};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use reqwest::blocking::Client;
use symphonia::core::audio::Signal;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use windows::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;

use crate::vk::{TimedLine, MIN_SYLLABLE_MS};

/// Ограничение загрузки: трек длиной в несколько минут укладывается с запасом.
const MAX_AUDIO_BYTES: u64 = 48 * 1024 * 1024;
/// Ширина окна громкости.
const WINDOW_MS: u64 = 25;
/// Длина кадра для спектрального потока: около 23 мс при 44,1 кГц.
const FFT_SIZE: usize = 1024;
/// Шаг кадров спектрального потока — сто кадров в секунду.
const FRAME_MS: u64 = 10;
/// Минимальное расстояние между атаками: быстрее человек не проговаривает.
const MIN_ONSET_MS: u64 = 75;
/// Минимальная длина тихого участка.
const MIN_SILENCE_MS: u64 = 100;
/// Если строка почти целиком лежит в тишине, значит, текст не от этой записи
/// (ремейк, другая версия) — такую строку не трогаем.
const MIN_LINE_COVERAGE: u64 = 15;
/// Даже при длинной тишине не оставляем от строки меньше этой доли: иначе
/// слова слипнутся в короткий огрызок и подсветка не успеет.
const MIN_LINE_SHARE: u64 = 20;
/// Нижняя граница вокального диапазона: ниже лежат бас и бочка.
const VOCAL_LOW_HZ: f64 = 300.0;
/// Верхняя граница вокального диапазона: выше — тарелки и шум.
const VOCAL_HIGH_HZ: f64 = 3400.0;

/// Фильтр второго порядка (RBJ, Direct Form II transposed).
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    fn high_pass(frequency: f64, rate: f64) -> Self {
        let (cosine, alpha) = Self::terms(frequency, rate);
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 + cosine) / 2.0 / a0,
            b1: -(1.0 + cosine) / a0,
            b2: (1.0 + cosine) / 2.0 / a0,
            a1: -2.0 * cosine / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn low_pass(frequency: f64, rate: f64) -> Self {
        let (cosine, alpha) = Self::terms(frequency, rate);
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 - cosine) / 2.0 / a0,
            b1: (1.0 - cosine) / a0,
            b2: (1.0 - cosine) / 2.0 / a0,
            a1: -2.0 * cosine / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn terms(frequency: f64, rate: f64) -> (f64, f64) {
        let omega = 2.0 * std::f64::consts::PI * frequency / rate;
        (
            omega.cos(),
            omega.sin() / (2.0 * std::f64::consts::FRAC_1_SQRT_2),
        )
    }

    fn process(&mut self, value: f64) -> f64 {
        let out = self.b0 * value + self.z1;
        self.z1 = self.b1 * value - self.a1 * out + self.z2;
        self.z2 = self.b2 * value - self.a2 * out;
        out
    }
}

/// Результат анализа звука.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Analysis {
    /// Тихие участки трека в миллисекундах: `(начало, конец)`.
    pub silences: Vec<(u64, u64)>,
    /// Всплески громкости — кандидаты в начала слов.
    pub onsets: Vec<u64>,
    /// Тихие провалы между слогами — кандидаты в границы слов.
    pub dips: Vec<u64>,
    pub short_gaps: Vec<(u64, u64)>,
}

/// Анализ скачанного трека с произвольным доступом к байтам для декодера.
pub fn download_and_analyze(url: &str) -> Result<Analysis> {
    if url.contains(".m3u8") {
        bail!("HLS-поток не анализируется");
    }
    let response = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("Не удалось создать HTTP-клиент")?
        .get(url)
        .send()
        .context("Не удалось скачать трек")?
        .error_for_status()
        .context("VK не отдала трек")?;
    analyze_download(
        response.take(MAX_AUDIO_BYTES),
        temporary_audio_file(&std::env::temp_dir()),
    )
}

fn temporary_audio_file(directory: &Path) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
        .open(directory.join(format!("snailx-align-{}.tmp", uuid::Uuid::new_v4())))
}

fn analyze_download(
    mut response: impl Read,
    temporary: std::io::Result<std::fs::File>,
) -> Result<Analysis> {
    if let Ok(mut file) = temporary {
        io::copy(&mut response, &mut file).context("Не удалось сохранить трек для анализа")?;
        file.rewind()
            .context("Не удалось открыть трек для анализа")?;
        analyze(file)
    } else {
        let mut body = Vec::new();
        response
            .read_to_end(&mut body)
            .context("Не удалось прочитать трек")?;
        analyze(Cursor::new(body))
    }
}

fn analyze(source: impl MediaSource + 'static) -> Result<Analysis> {
    let profile = profile(source)?;
    Ok(Analysis {
        silences: spans(&profile.energy),
        onsets: spectral_onsets(&profile),
        dips: dips(&profile.energy),
        short_gaps: short_gaps(&profile.energy),
    })
}

/// Тихие участки трека в миллисекундах: `(начало, конец)`.
#[cfg(test)]
fn silences(bytes: Vec<u8>) -> Result<Vec<(u64, u64)>> {
    analyze(Cursor::new(bytes)).map(|analysis| analysis.silences)
}

/// Громкость по окнам `WINDOW_MS` и спектральный поток по кадрам `FRAME_MS`.
struct Profile {
    /// RMS отфильтрованного сигнала: по нему считаются тишина и провалы.
    energy: Vec<f32>,
    /// Функция спектрального потока: насколько кадр стал ярче предыдущего.
    flux: Vec<f32>,
    /// Шаг кадров функции потока в миллисекундах.
    hop_ms: u64,
    /// Длина одного кадра в миллисекундах.
    frame_ms: u64,
}

/// Один проход по звуку: громкость для тишины и спектр для атак.
fn profile(source: impl MediaSource + 'static) -> Result<Profile> {
    let source = MediaSourceStream::new(Box::new(source), Default::default());
    let probed = symphonia::default::get_probe()
        .format(
            &Hint::new(),
            source,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .context("Не удалось разобрать аудио")?;
    let mut format = probed.format;
    let track = format
        .default_track()
        .context("В треке нет звуковой дорожки")?;
    let track_id = track.id;
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .context("Не удалось создать декодер")?;
    let sample_rate = u64::from(track.codec_params.sample_rate.unwrap_or(44_100)).max(1);
    let window = (sample_rate * WINDOW_MS / 1000).max(1) as usize;
    let hop = (sample_rate * FRAME_MS / 1000).max(1) as usize;
    // Вокал живёт между 300 и 3400 Гц. Полосовой фильтр убирает бас, бочку и
    // тарелки, поэтому тишина и провалы считаются по голосу, а не по ритму.
    let mut high = Biquad::high_pass(VOCAL_LOW_HZ, sample_rate as f64);
    let mut low = Biquad::low_pass(VOCAL_HIGH_HZ, sample_rate as f64);
    let mut energy = Vec::new();
    let mut flux = Vec::new();
    let mut buffer = None;
    let mut sum = 0.0f64;
    let mut count = 0usize;
    // Кольцо последних сэмплов: из него собирается кадр для спектра.
    let mut ring = vec![0.0f32; FFT_SIZE];
    let mut ring_at = 0usize;
    let mut since_hop = 0usize;
    let hann: Vec<f32> = (0..FFT_SIZE)
        .map(|index| {
            let angle = 2.0 * std::f32::consts::PI * index as f32 / (FFT_SIZE - 1) as f32;
            0.5 - 0.5 * angle.cos()
        })
        .collect();
    let rate = sample_rate as f32;
    let bin_from = ((VOCAL_LOW_HZ as f32) * FFT_SIZE as f32 / rate)
        .floor()
        .max(1.0) as usize;
    let bin_to = ((VOCAL_HIGH_HZ as f32) * FFT_SIZE as f32 / rate)
        .ceil()
        .min((FFT_SIZE / 2) as f32) as usize;
    let bins = bin_to + 1 - bin_from;
    let mut spectrum = vec![0.0f32; bins];
    let mut previous = vec![0.0f32; bins];
    let mut real = vec![0.0f32; FFT_SIZE];
    let mut imag = vec![0.0f32; FFT_SIZE];
    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(_)) | Err(SymphoniaError::ResetRequired) => break,
            Err(error) => return Err(error.into()),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(error) => return Err(error.into()),
        };
        if buffer.is_none() {
            buffer = Some(decoded.make_equivalent::<f32>());
        }
        let samples = buffer.as_mut().expect("буфер создан");
        decoded.convert(samples);
        let channels = samples.spec().channels.count().max(1);
        for frame in 0..samples.frames() {
            let mut value = 0.0f32;
            for channel in 0..channels {
                value += samples.chan(channel)[frame];
            }
            let mono = f64::from(value / channels as f32);
            let filtered = low.process(high.process(mono));
            sum += filtered * filtered;
            count += 1;
            if count == window {
                energy.push((sum / count as f64).sqrt() as f32);
                sum = 0.0;
                count = 0;
            }
            ring[ring_at] = mono as f32;
            ring_at = (ring_at + 1) % FFT_SIZE;
            since_hop += 1;
            if since_hop == hop {
                since_hop = 0;
                for index in 0..FFT_SIZE {
                    real[index] = ring[(ring_at + index) % FFT_SIZE] * hann[index];
                    imag[index] = 0.0;
                }
                fft(&mut real, &mut imag);
                let mut novelty = 0.0f32;
                for (slot, bin) in (bin_from..=bin_to).enumerate() {
                    let magnitude = (real[bin] * real[bin] + imag[bin] * imag[bin]).sqrt();
                    // Логарифм сжимает громкий инструментал, чтобы голос не тонул.
                    let level = (1.0 + 10.0 * magnitude).ln();
                    spectrum[slot] = level;
                    novelty += (level - previous[slot]).max(0.0);
                }
                previous.copy_from_slice(&spectrum);
                flux.push(novelty);
            }
        }
    }
    if count > 0 {
        energy.push((sum / count as f64).sqrt() as f32);
    }
    Ok(Profile {
        energy,
        flux,
        hop_ms: FRAME_MS,
        frame_ms: FFT_SIZE as u64 * 1000 / sample_rate,
    })
}

/// Преобразование Фурье на месте: radix-2, без внешних библиотек.
fn fft(real: &mut [f32], imag: &mut [f32]) {
    let size = real.len();
    if size < 2 {
        return;
    }
    let mut reversed = 0usize;
    for index in 1..size {
        let mut bit = size >> 1;
        while reversed & bit != 0 {
            reversed ^= bit;
            bit >>= 1;
        }
        reversed |= bit;
        if index < reversed {
            real.swap(index, reversed);
            imag.swap(index, reversed);
        }
    }
    let mut len = 2usize;
    while len <= size {
        let angle = -2.0 * std::f32::consts::PI / len as f32;
        let (step_real, step_imag) = (angle.cos(), angle.sin());
        let mut start = 0usize;
        while start < size {
            let (mut cur_real, mut cur_imag) = (1.0f32, 0.0f32);
            for offset in 0..len / 2 {
                let left = start + offset;
                let right = left + len / 2;
                let product_real = real[right] * cur_real - imag[right] * cur_imag;
                let product_imag = real[right] * cur_imag + imag[right] * cur_real;
                real[right] = real[left] - product_real;
                imag[right] = imag[left] - product_imag;
                real[left] += product_real;
                imag[left] += product_imag;
                let next_real = cur_real * step_real - cur_imag * step_imag;
                cur_imag = cur_real * step_imag + cur_imag * step_real;
                cur_real = next_real;
            }
            start += len;
        }
        len <<= 1;
    }
}

/// Порог тишины считается от громких окон трека: тихая акустика и громкий
/// мастер обрабатываются одинаково, а инструментальный фон в паузах ниже
/// голоса остаётся тишиной.
fn spans(energies: &[f32]) -> Vec<(u64, u64)> {
    if energies.is_empty() {
        return Vec::new();
    }
    let mut sorted = energies.to_vec();
    sorted.sort_by(f32::total_cmp);
    let loud = sorted[(sorted.len() * 9 / 10).min(sorted.len() - 1)];
    let threshold = (loud * 0.08).clamp(0.002, 0.03);
    let mut spans: Vec<(u64, u64)> = Vec::new();
    let mut start = None;
    for (index, energy) in energies.iter().enumerate() {
        let begin = index as u64 * WINDOW_MS;
        if *energy < threshold {
            start.get_or_insert(begin);
        } else if let Some(from) = start.take() {
            if begin.saturating_sub(from) >= MIN_SILENCE_MS {
                push_span(&mut spans, from, begin);
            }
        }
    }
    if let Some(from) = start {
        let end = energies.len() as u64 * WINDOW_MS;
        if end.saturating_sub(from) >= MIN_SILENCE_MS {
            push_span(&mut spans, from, end);
        }
    }
    spans
}

fn push_span(spans: &mut Vec<(u64, u64)>, from: u64, to: u64) {
    if let Some(last) = spans.last_mut() {
        if from.saturating_sub(last.1) <= WINDOW_MS {
            last.1 = to;
            return;
        }
    }
    spans.push((from, to));
}

// Два тихих окна между более громкими участками. Сравнение с соседним
// звуком позволяет заметить паузу, даже когда в ней остаётся тихий фон.
fn short_gaps(energy: &[f32]) -> Vec<(u64, u64)> {
    energy
        .windows(8)
        .enumerate()
        .filter(|(_, windows)| {
            let peak = |frames: &[f32]| frames.iter().copied().fold(0.0, f32::max);
            let sides = peak(&windows[..3]).min(peak(&windows[5..]));
            sides >= 0.012 && peak(&windows[3..5]) <= sides * 0.55
        })
        .map(|(index, _)| {
            let from = (index as u64 + 3) * WINDOW_MS;
            (from, from + 2 * WINDOW_MS)
        })
        .collect()
}

/// Атаки звука: рост громкости над локальным уровнем последних 400 мс.
/// Глобальный порог не годится: после громкого припева тихое начало слова
/// выше него уже не поднимается. Это запасной путь, когда спектр не посчитан.
fn energy_onsets(energies: &[f32]) -> Vec<u64> {
    if energies.len() < 4 {
        return Vec::new();
    }
    let mut sorted = energies.to_vec();
    sorted.sort_by(f32::total_cmp);
    let median = sorted[sorted.len() / 2];
    let gate = (median * 0.2).max(0.001);
    let mut onsets: Vec<u64> = Vec::new();
    for index in 1..energies.len() {
        let level = energies[index];
        if level < gate || level <= energies[index - 1] * 1.05 {
            continue;
        }
        let from = index.saturating_sub((400 / WINDOW_MS) as usize);
        let mut recent = energies[from..index].to_vec();
        recent.sort_by(f32::total_cmp);
        let baseline = recent[recent.len() / 2];
        if level < baseline * 1.5 + 0.0015 {
            continue;
        }
        let at = index as u64 * WINDOW_MS;
        if onsets
            .last()
            .is_none_or(|&last| at.saturating_sub(last) >= MIN_ONSET_MS)
        {
            onsets.push(at);
        }
    }
    onsets
}

/// Атаки по спектральному потоку: кадр стал заметно ярче предыдущего во всей
/// полосе голоса. Согласная перед гласной («с», «т», «к») почти не меняет
/// громкость, но резко меняет спектр — по уровню её не видно, по потоку видно.
fn spectral_onsets(profile: &Profile) -> Vec<u64> {
    let flux = &profile.flux;
    if flux.len() < 12 {
        return energy_onsets(&profile.energy);
    }
    let mut onsets: Vec<u64> = Vec::new();
    let mut recent: Vec<f32> = Vec::with_capacity(8);
    for index in 2..flux.len() - 2 {
        let value = flux[index];
        if value <= 0.0
            || flux[index - 1] > value
            || flux[index + 1] > value
            || flux[index - 2] > value
            || flux[index + 2] > value
        {
            continue;
        }
        recent.clear();
        recent.extend_from_slice(&flux[index.saturating_sub(8)..index]);
        recent.sort_by(f32::total_cmp);
        let baseline = recent[recent.len() / 2];
        // Порог относительный: тихий куплет и громкий припев ловятся одинаково.
        if value < baseline * 1.5 + 0.05 {
            continue;
        }
        let peak = index as u64 * profile.hop_ms + profile.frame_ms;
        let at = backtrack(&profile.energy, peak);
        if onsets
            .last()
            .is_none_or(|&last| at.saturating_sub(last) >= MIN_ONSET_MS)
        {
            onsets.push(at);
        }
    }
    if onsets.len() < 3 {
        return energy_onsets(&profile.energy);
    }
    onsets
}

/// Пик спектрального потока приходится на середину атаки, а подсветка должна
/// включаться с началом голоса. Поэтому от пика отступаем к тихому окну перед
/// ним — но только если провал действительно есть, иначе оставляем как есть.
fn backtrack(energy: &[f32], at: u64) -> u64 {
    const BACK_MS: u64 = 75;
    if energy.is_empty() {
        return at;
    }
    let from = (at.saturating_sub(BACK_MS) / WINDOW_MS) as usize;
    let to = (((at / WINDOW_MS) as usize) + 1).min(energy.len());
    if from + 1 >= to {
        return at;
    }
    let slice = &energy[from..to];
    let loud = slice.iter().copied().fold(0.0f32, f32::max);
    let quiet = slice.iter().copied().fold(f32::MAX, f32::min);
    if loud <= 0.0 || quiet * 1.25 > loud {
        return at;
    }
    let mut best = from;
    for index in from..to {
        if energy[index] < energy[best] {
            best = index;
        }
    }
    best as u64 * WINDOW_MS
}

/// Тихие провалы между слогами: локальные минимумы громкости, заметно
/// уступающие соседям. Между словами голос почти всегда проседает, поэтому
/// такая точка — хороший кандидат на границу, даже если атаки не было.
fn dips(energies: &[f32]) -> Vec<u64> {
    if energies.len() < 3 {
        return Vec::new();
    }
    let mut dips: Vec<u64> = Vec::new();
    for index in 1..energies.len() - 1 {
        let level = energies[index];
        if level > energies[index - 1] || level > energies[index + 1] {
            continue;
        }
        let around = energies[index - 1].max(energies[index + 1]);
        if level * 1.15 > around {
            continue;
        }
        let at = index as u64 * WINDOW_MS;
        if dips
            .last()
            .is_none_or(|&last| at.saturating_sub(last) >= 80)
        {
            dips.push(at);
        }
    }
    dips
}

fn inside_silence(silences: &[(u64, u64)], position: u64) -> bool {
    let next = silences.partition_point(|&(begin, _)| begin <= position);
    next > 0 && position < silences[next - 1].1
}

/// Сдвиг надёжен, когда несколько разных переходов из тишины подтверждают
/// одно и то же отклонение. Атаки среди непрерывного звука здесь не опоры.
fn estimate_offset(lyrics: &[TimedLine], analysis: &Analysis) -> Option<i64> {
    const SEARCH_MS: u64 = 1200;
    const AGREEMENT_MS: u64 = 80;
    const MIN_ANCHORS: usize = 4;
    let mut offsets = Vec::new();
    let mut used = std::collections::HashSet::new();
    for line in lyrics.iter().filter(|line| !line.exact_words) {
        let first = analysis
            .silences
            .partition_point(|&(_, end)| end < line.begin.saturating_sub(SEARCH_MS));
        let boundary = analysis.silences[first..]
            .iter()
            .take_while(|&&(_, end)| end <= line.begin.saturating_add(SEARCH_MS))
            .map(|&(_, end)| end)
            .filter(|&end| {
                let index = analysis.onsets.partition_point(|&time| time < end);
                analysis
                    .onsets
                    .get(index)
                    .is_some_and(|&time| time - end <= 100)
            })
            .min_by_key(|&end| end.abs_diff(line.begin));
        if let Some(boundary) = boundary.filter(|end| used.insert(*end)) {
            offsets.push((i128::from(boundary) - i128::from(line.begin)) as i64);
        }
    }
    if offsets.len() < MIN_ANCHORS {
        return None;
    }
    offsets.sort_unstable();
    let median = offsets[offsets.len() / 2];
    let inliers = offsets
        .iter()
        .filter(|&&offset| offset.abs_diff(median) <= AGREEMENT_MS)
        .count();
    (median.unsigned_abs() >= 100 && inliers >= MIN_ANCHORS && inliers * 4 >= offsets.len() * 3)
        .then_some(median)
}

fn shift_lines(lyrics: &mut [TimedLine], offset: i64) {
    let starts = lyrics.iter().map(|line| {
        if line.exact_words {
            line.begin
        } else {
            line.begin.saturating_add_signed(offset)
        }
    });
    if !starts
        .clone()
        .zip(starts.skip(1))
        .all(|(first, second)| first <= second)
    {
        return;
    }
    for line in lyrics.iter_mut().filter(|line| !line.exact_words) {
        line.set_span(
            line.begin.saturating_add_signed(offset),
            line.end.saturating_add_signed(offset),
        );
    }
}

/// Уточняет строки по звуку: срезает тишину по краям, раскладывает слова
/// только по озвученным отрезкам и притягивает начала слов к атакам.
pub fn apply(lyrics: &mut [TimedLine], analysis: &Analysis) {
    // Тайминги источника бывают сдвинуты целиком: текст приходит с опозданием
    // или раньше звука. Такой общий сдвиг убираем один раз на весь трек.
    if let Some(offset) = estimate_offset(lyrics, analysis) {
        shift_lines(lyrics, offset);
    }
    // Начало строки нельзя завести за начало следующей: по началам строк
    // ищется активная строка, и порядок должен остаться возрастающим.
    let limits: Vec<u64> = lyrics
        .iter()
        .map(|line| line.begin)
        .skip(1)
        .chain(std::iter::once(u64::MAX))
        .collect();
    for (index, line) in lyrics.iter_mut().enumerate() {
        if line.exact_words {
            continue;
        }
        let span = line.end.saturating_sub(line.begin);
        if span == 0 {
            continue;
        }
        // Текст бывает от ремейка или другой версии записи: тайминги тогда
        // не совпадают со звуком. Если строка почти целиком лежит в тишине,
        // звук её не подтверждает — оставляем тайминг как есть.
        let voiced_share: u64 = voiced(&analysis.silences, line.begin, line.end)
            .iter()
            .map(|(from, to)| to - from)
            .sum();
        if voiced_share * 100 < span * MIN_LINE_COVERAGE {
            continue;
        }
        let mut begin = line.begin;
        let mut end = line.end;
        if let Some(&(_, to)) = analysis
            .silences
            .iter()
            .find(|&&(from, to)| from <= begin && begin < to)
        {
            begin = to;
        }
        let words = line.syllables.len().max(1) as u64;
        if let Some(&(from, _)) = analysis
            .silences
            .iter()
            .find(|&&(from, to)| from < end && to >= end)
        {
            end = from;
        }
        // Строку не сжимаем до огрызка: на каждое слово должно остаться
        // хотя бы одно минимальное «слово» времени.
        let word_gap = minimum_word_span(end.saturating_sub(begin), words);
        let min_span = (span * MIN_LINE_SHARE / 100).max(words * word_gap);
        if end.saturating_sub(begin) < min_span {
            continue;
        }
        begin = begin.min(limits[index]);
        if begin >= end {
            continue;
        }
        // Начало строки сдвигаем к ближайшей атаке: подсветка включается
        // вместе со звуком, а не по приблизительному таймингу ответа VK.
        if let Some(&onset) = analysis
            .onsets
            .iter()
            .filter(|&&onset| onset >= begin && onset - begin <= 300)
            .filter(|&&onset| !inside_silence(&analysis.silences, onset))
            .min_by_key(|&&onset| onset)
        {
            if end.saturating_sub(onset) >= min_span && onset < limits[index] {
                begin = onset;
            }
        }
        let voiced = voiced(&analysis.silences, begin, end);
        let total: u64 = voiced.iter().map(|(from, to)| to - from).sum();
        if voiced.len() >= 2 && total >= 2 * MIN_SYLLABLE_MS {
            distribute(line, &voiced);
            line.begin = begin;
            line.end = end;
            snap(line, analysis);
        } else {
            if (begin != line.begin || end != line.end) && end - begin >= 2 * word_gap {
                line.set_span(begin, end);
            }
            // Быстрая читка и повторы: каждая атака — начало слова.
            if !by_onsets(line, &analysis.onsets) {
                snap(line, analysis);
            }
        }
        if words >= 3 && span / words <= 300 && line.end == limits[index] {
            trim_shared_line_end(line, analysis);
        }
    }
}

// Для LRC конец часто подставляется из начала следующей строки. Меняем
// только хвост последнего слова, сохраняя атаки остальных слов.
fn trim_shared_line_end(line: &mut TimedLine, analysis: &Analysis) {
    let end = line.end;
    let nearby_gap = |gaps: &[(u64, u64)]| {
        let last = gaps.partition_point(|&(_, to)| to <= end.saturating_add(WINDOW_MS));
        last.checked_sub(1)
            .and_then(|index| gaps.get(index))
            .filter(|&&(_, to)| to.abs_diff(end) <= WINDOW_MS)
            .map(|&(from, _)| from)
    };
    let Some(from) = nearby_gap(&analysis.silences).or_else(|| nearby_gap(&analysis.short_gaps))
    else {
        return;
    };
    if let Some(last) = line.syllables.last_mut() {
        let finish = from.max(last.begin.saturating_add(MIN_ONSET_MS));
        if finish < last.end {
            last.end = finish;
            line.end = finish;
        }
    }
}

/// Собирает тайминги для текста без готовой синхронизации: строки
/// раскладываются по озвученным отрезкам трека, чтобы пение не попадало
/// в длинные инструментальные паузы. Если анализ недоступен или звучащих
/// участков слишком мало, строки делят длительность равномерно.
pub fn generate(text: &[String], analysis: &Analysis, duration_ms: u64) -> Vec<TimedLine> {
    let lines: Vec<&str> = text
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return Vec::new();
    }
    let voiced = whole_voiced(&analysis.silences, duration_ms);
    let voiced_total: u64 = voiced.iter().map(|(from, to)| to - from).sum();
    let bounds = if voiced_total >= (lines.len() as u64) * MIN_SYLLABLE_MS * 2 {
        spread_virtual(&lines, &voiced)
    } else {
        even_bounds(lines.len(), duration_ms)
    };
    lines
        .into_iter()
        .zip(bounds)
        .map(|(line, (begin, end))| TimedLine::from_text(line, begin, end))
        .collect()
}

/// Озвученные отрезки всего трека.
fn whole_voiced(silences: &[(u64, u64)], duration_ms: u64) -> Vec<(u64, u64)> {
    if duration_ms == 0 {
        return Vec::new();
    }
    let mut out = voiced(silences, 0, duration_ms);
    out.retain(|(from, to)| to - from >= 200);
    out
}

/// Раскладывает строки по виртуальному времени озвученных отрезков:
/// длинная строка получает больше времени, паузы между отрезками пропускаются.
fn spread_virtual(lines: &[&str], voiced: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let weights: Vec<usize> = lines.iter().map(|line| weight(line)).collect();
    let total: usize = weights.iter().sum();
    let voiced_total: u64 = voiced.iter().map(|(from, to)| to - from).sum();
    if total == 0 || voiced_total == 0 {
        return Vec::new();
    }
    let mut bounds = Vec::with_capacity(lines.len());
    let mut passed = 0usize;
    let mut previous = 0u64;
    for weight in weights {
        let begin_v = passed as f64 / total as f64 * voiced_total as f64;
        passed += weight;
        let end_v = passed as f64 / total as f64 * voiced_total as f64;
        let begin = map_virtual(voiced, begin_v + 0.001).max(previous);
        let mut end = map_virtual(voiced, (end_v - 0.001).max(0.0));
        // Строка целиком остаётся в озвученном отрезке, где она началась,
        // иначе она «перетекает» в следующий кусок через паузу.
        if let Some(&(from, to)) = voiced
            .iter()
            .find(|&&(from, to)| begin >= from && begin < to)
        {
            let begin = begin.max(from).min(to.saturating_sub(MIN_SYLLABLE_MS));
            end = end.min(to);
            if end < begin.saturating_add(MIN_SYLLABLE_MS) {
                end = begin.saturating_add(MIN_SYLLABLE_MS);
            }
            bounds.push((begin, end));
            previous = end;
            continue;
        }
        if end < begin.saturating_add(MIN_SYLLABLE_MS) {
            end = begin.saturating_add(MIN_SYLLABLE_MS);
        }
        bounds.push((begin, end));
        previous = end;
    }
    bounds
}

/// Переводит позицию в виртуальном времени (сумма озвученных отрезков)
/// в реальное время трека.
fn map_virtual(voiced: &[(u64, u64)], offset: f64) -> u64 {
    let mut left = offset;
    for &(from, to) in voiced {
        let length = (to - from) as f64;
        if left < length {
            return from + left.round_ties_even() as u64;
        }
        left -= length;
    }
    voiced.last().map_or(0, |&(_, to)| to)
}

/// Равномерное деление длительности: используется, когда звук не разобрать.
fn even_bounds(count: usize, duration_ms: u64) -> Vec<(u64, u64)> {
    if count == 0 {
        return Vec::new();
    }
    let total = if duration_ms == 0 {
        count as u64 * 3000
    } else {
        duration_ms
    };
    let step = (total / count as u64).max(MIN_SYLLABLE_MS);
    (0..count)
        .map(|index| {
            let begin = index as u64 * step;
            let end = if index + 1 == count {
                total.max(begin + step)
            } else {
                begin + step
            };
            (begin, end)
        })
        .collect()
}

/// Озвученные отрезки внутри строки: дополнение тишины до `[begin, end)`.
fn voiced(silences: &[(u64, u64)], begin: u64, end: u64) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut cursor = begin;
    for &(from, to) in silences {
        if to <= cursor || from >= end {
            continue;
        }
        if from > cursor {
            out.push((cursor, from.min(end)));
        }
        cursor = cursor.max(to);
        if cursor >= end {
            break;
        }
    }
    if cursor < end {
        out.push((cursor, end));
    }
    out.retain(|(from, to)| to - from >= 100);
    out
}

/// Вес слова для распределения по времени: число гласных ближе к числу
/// слогов, а значит и к длительности, чем число символов. Подпевки в скобках
/// время у основных слов не забирают: «(уа-о-о-о)» — это один короткий
/// возглас, а не семь полноценных гласных.
fn weight(text: &str) -> usize {
    let mut depth = 0usize;
    let mut vowels = 0usize;
    for symbol in text.to_lowercase().chars() {
        match symbol {
            '(' | '[' | '{' => {
                depth += 1;
                continue;
            }
            ')' | ']' | '}' => {
                depth = depth.saturating_sub(1);
                continue;
            }
            _ => {}
        }
        if depth == 0 && is_vowel(symbol) {
            vowels += 1;
        }
    }
    vowels.clamp(1, 4)
}

fn is_vowel(symbol: char) -> bool {
    matches!(
        symbol,
        'а' | 'е'
            | 'ё'
            | 'и'
            | 'о'
            | 'у'
            | 'ы'
            | 'э'
            | 'ю'
            | 'я'
            | 'a'
            | 'e'
            | 'i'
            | 'o'
            | 'u'
            | 'y'
    )
}

fn minimum_word_span(span: u64, word_count: u64) -> u64 {
    if span / word_count.max(1) <= 300 {
        MIN_ONSET_MS
    } else {
        MIN_SYLLABLE_MS
    }
}

/// Быстрая читка и повторы: «стыдно, стыдно, стыдно» поётся короткими
/// атаками, и пропорциональное деление начинает отставать от голоса.
/// Если внутри строки ровно столько же атак, сколько слов, каждое слово
/// начинается со своей атаки, а не с расчётной доли строки.
fn by_onsets(line: &mut TimedLine, onsets: &[u64]) -> bool {
    let count = line.syllables.len();
    if count < 3 || line.end <= line.begin {
        return false;
    }
    let gap = minimum_word_span(line.end - line.begin, count as u64);
    let mut inside: Vec<u64> = onsets
        .iter()
        .copied()
        .filter(|&onset| onset >= line.begin && onset + gap <= line.end)
        .collect();
    if inside.len() != count {
        if gap != MIN_ONSET_MS || inside.len() < count || inside.len() > count + 2 || count > 64 {
            return false;
        }
        let Some(selected) = select_word_attacks(line, &inside, gap) else {
            return false;
        };
        inside = selected;
    }
    if inside[0].saturating_sub(line.begin) > 400 {
        return false;
    }
    if inside
        .windows(2)
        .any(|pair| pair[1].saturating_sub(pair[0]) < gap)
    {
        return false;
    }
    for (index, &begin) in inside.iter().enumerate() {
        let end = inside.get(index + 1).copied().unwrap_or(line.end);
        line.syllables[index].begin = begin;
        line.syllables[index].end = end;
    }
    true
}

/// На плотной читке допускаем до двух лишних всплесков. Выбираем цепочку
/// целиком: одна атака на слово, порядок и минимальный интервал сохраняются.
fn select_word_attacks(line: &TimedLine, onsets: &[u64], gap: u64) -> Option<Vec<u64>> {
    let count = line.syllables.len();
    let mut costs = vec![vec![None::<(u64, usize)>; onsets.len()]; count];
    for (word, syllable) in line.syllables.iter().enumerate() {
        for (candidate, &onset) in onsets.iter().enumerate() {
            let error = onset.abs_diff(syllable.begin);
            if error > 250 {
                continue;
            }
            costs[word][candidate] = if word == 0 {
                Some((error, 0))
            } else {
                costs[word - 1][..candidate]
                    .iter()
                    .enumerate()
                    .filter(|(previous, _)| onset - onsets[*previous] >= gap)
                    .filter_map(|(previous, cost)| cost.map(|(cost, _)| (cost + error, previous)))
                    .min()
            };
        }
    }
    let mut candidate = costs[count - 1]
        .iter()
        .enumerate()
        .filter_map(|(index, cost)| cost.map(|(cost, _)| (cost, index)))
        .min()?
        .1;
    let mut selected = vec![0; count];
    for word in (0..count).rev() {
        selected[word] = onsets[candidate];
        candidate = costs[word][candidate]?.1;
    }
    Some(selected)
}

/// Раскладывает слова по озвученным отрезкам: вес слова задаёт его место
/// среди звучащих участков, а не по всей строке вместе с паузами.
fn distribute(line: &mut TimedLine, voiced: &[(u64, u64)]) {
    if line.syllables.is_empty() {
        return;
    }
    let lengths: Vec<usize> = line
        .syllables
        .iter()
        .map(|syllable| weight(&syllable.text))
        .collect();
    let total: usize = lengths.iter().sum();
    let voiced_total: u64 = voiced.iter().map(|(from, to)| to - from).sum();
    if total == 0 || voiced_total == 0 {
        return;
    }
    let mut centers = Vec::with_capacity(lengths.len());
    let mut passed = 0usize;
    for length in &lengths {
        let center = (passed as f64 + *length as f64 / 2.0) / total as f64 * voiced_total as f64;
        centers.push(center.round() as u64);
        passed += length;
    }
    let mut starts = Vec::with_capacity(voiced.len());
    let mut virtual_start = 0u64;
    for &(from, to) in voiced {
        starts.push(virtual_start);
        virtual_start += to - from;
    }
    let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); voiced.len()];
    for (index, center) in centers.iter().enumerate() {
        let mut slot = voiced.len() - 1;
        for (position, &start) in starts.iter().enumerate() {
            if *center < start + (voiced[position].1 - voiced[position].0) {
                slot = position;
                break;
            }
        }
        buckets[slot].push(index);
    }
    for (position, words) in buckets.iter().enumerate() {
        if words.is_empty() {
            continue;
        }
        let (from, to) = voiced[position];
        let bucket: usize = words.iter().map(|&index| lengths[index]).sum();
        let mut cursor = from as f64;
        for (order, &word) in words.iter().enumerate() {
            let share = (to - from) as f64 * (lengths[word] as f64 / bucket as f64);
            let mut begin = (cursor.round_ties_even() as u64).max(from);
            cursor += share;
            let mut finish = if order + 1 == words.len() {
                to
            } else {
                cursor.round_ties_even() as u64
            };
            finish = finish.min(to);
            if finish <= begin {
                finish = begin.saturating_add(MIN_SYLLABLE_MS).min(to);
                if finish <= begin {
                    begin = finish.saturating_sub(MIN_SYLLABLE_MS);
                }
            }
            line.syllables[word].begin = begin;
            line.syllables[word].end = finish;
        }
    }
}

/// Притягивает границы слов к звуку: сначала к ближайшей атаке, иначе —
/// к тихому провалу между слогами. Разрывы между звучащими участками
/// остаются без подсветки, а окно не даёт взять чужой всплеск.
fn snap(line: &mut TimedLine, analysis: &Analysis) {
    const ONSET_TOLERANCE_MS: u64 = 350;
    const DIP_TOLERANCE_MS: u64 = 160;
    let count = line.syllables.len();
    if count < 2 || line.end <= line.begin {
        return;
    }
    let gap = minimum_word_span(line.end - line.begin, count as u64);
    for index in 1..count {
        let previous = &line.syllables[index - 1];
        let word = &line.syllables[index];
        if previous.end != word.begin {
            continue;
        }
        let expected = word.begin;
        let acceptable = |point: u64| {
            point >= previous.begin + gap && point < line.end && word.end >= point + gap
        };
        let onset = analysis
            .onsets
            .iter()
            .copied()
            .filter(|&onset| onset.abs_diff(expected) <= ONSET_TOLERANCE_MS)
            .filter(|&onset| acceptable(onset))
            .min_by_key(|&onset| onset.abs_diff(expected));
        let dip = analysis
            .dips
            .iter()
            .copied()
            .filter(|&dip| dip.abs_diff(expected) <= DIP_TOLERANCE_MS)
            .filter(|&dip| acceptable(dip))
            .min_by_key(|&dip| dip.abs_diff(expected));
        if let Some(boundary) = onset.or(dip) {
            line.syllables[index - 1].end = boundary;
            line.syllables[index].begin = boundary;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires local audio and line timings"]
    fn export_word_timings() -> Result<()> {
        let fixture = std::path::PathBuf::from(
            std::env::var_os("MUSICM_ALIGNMENT_FIXTURE")
                .context("set MUSICM_ALIGNMENT_FIXTURE to the audio and lyrics folder")?,
        );
        let audio = std::fs::File::open(fixture.join("audio.wav"))?;
        let source: Vec<(u64, u64, String)> =
            serde_json::from_slice(&std::fs::read(fixture.join("lines.json"))?)?;
        let mut lines: Vec<_> = source
            .iter()
            .map(|(begin, end, text)| TimedLine::new(*begin, *end, text))
            .collect();
        let analysis = analyze(audio)?;
        apply(&mut lines, &analysis);
        let output: Vec<_> = lines
            .iter()
            .map(|line| {
                line.syllables
                    .iter()
                    .map(|word| (&word.text, word.begin, word.end))
                    .collect::<Vec<_>>()
            })
            .collect();
        std::fs::write(
            fixture.join("musicm.json"),
            serde_json::to_vec_pretty(&output)?,
        )?;
        Ok(())
    }

    fn line(begin: u64, end: u64, text: &str) -> TimedLine {
        TimedLine::new(begin, end, text)
    }

    fn analysis(silences: &[(u64, u64)], onsets: &[u64]) -> Analysis {
        analysis_with_dips(silences, onsets, &[])
    }

    fn analysis_with_dips(silences: &[(u64, u64)], onsets: &[u64], dips: &[u64]) -> Analysis {
        Analysis {
            silences: silences.to_vec(),
            onsets: onsets.to_vec(),
            dips: dips.to_vec(),
            short_gaps: Vec::new(),
        }
    }

    #[test]
    fn finishes_dense_line_before_a_short_gap_with_background_sound() {
        let energy = [0.06, 0.04, 0.06, 0.02, 0.01, 0.04, 0.06, 0.05];
        let gaps = short_gaps(&energy);
        assert_eq!(gaps, vec![(75, 125)]);
        let mut lyrics = [
            line(400, 910, "го го го ещё"),
            line(910, 1600, "новая строка"),
        ];
        let mut baseline = lyrics.clone();
        let mut analysis = analysis(&[], &[]);
        apply(&mut baseline, &analysis);
        analysis.short_gaps = gaps
            .iter()
            .map(|&(from, to)| (from + 800, to + 800))
            .collect();
        apply(&mut lyrics, &analysis);
        assert!(lyrics[0]
            .syllables
            .iter()
            .zip(&baseline[0].syllables)
            .all(|(word, prior)| word.begin == prior.begin));
        assert_eq!(lyrics[0].end, 875);
        assert_eq!(lyrics[0].syllables.last().unwrap().end, 875);
        assert_eq!(lyrics[1].begin, 910);
    }

    #[test]
    fn corrects_a_consistent_offset_using_distinct_audio_boundaries() {
        let mut lyrics: Vec<_> = [1300, 4300, 7300, 10300]
            .into_iter()
            .map(|start| line(start, start + 1000, "word word"))
            .collect();
        let audio = analysis(
            &[(700, 1000), (3700, 4000), (6700, 7000), (9700, 10000)],
            &[1000, 4000, 7000, 10000],
        );
        assert_eq!(estimate_offset(&lyrics, &audio), Some(-300));
        apply(&mut lyrics, &audio);
        assert_eq!(
            lyrics.iter().map(|line| line.begin).collect::<Vec<_>>(),
            [1000, 4000, 7000, 10000]
        );
        assert!(estimate_offset(&lyrics[..3], &audio).is_none());
    }

    #[test]
    fn an_offset_keeps_exact_word_marks_and_line_order() {
        let mut exact = line(1000, 1600, "exact line");
        exact.exact_words = true;
        let mut lyrics = [line(600, 900, "early"), exact, line(1500, 2100, "later")];
        shift_lines(&mut lyrics, 600);
        assert_eq!(lyrics[0].begin, 600);
        shift_lines(&mut lyrics, 200);
        assert_eq!(lyrics[0].begin, 800);
        assert_eq!(lyrics[1].begin, 1000);
        assert_eq!(lyrics[1].syllables[0].begin, 1000);
    }

    #[test]
    fn trims_leading_and_trailing_silence_and_keeps_words_inside() {
        let mut lyrics = vec![line(0, 3000, "hello world")];
        apply(&mut lyrics, &analysis(&[(0, 1000), (2000, 3000)], &[]));
        let line = &lyrics[0];
        assert_eq!(line.begin, 1000);
        assert_eq!(line.end, 2000);
        assert!(line
            .syllables
            .iter()
            .all(|s| s.begin >= 1000 && s.end <= 2000));
    }

    #[test]
    fn keeps_a_line_when_trimming_would_leave_it_too_short() {
        let mut lyrics = vec![line(0, 300, "a")];
        apply(&mut lyrics, &analysis(&[(0, 250)], &[]));
        assert_eq!(lyrics[0].begin, 0);
        assert_eq!(lyrics[0].end, 300);
    }

    #[test]
    fn leaves_lines_alone_when_the_text_is_from_another_version() {
        // Ремейк или другая запись: строка почти целиком в тишине.
        let mut lyrics = vec![line(0, 3000, "hello world")];
        let before: Vec<_> = lyrics[0]
            .syllables
            .iter()
            .map(|s| (s.begin, s.end))
            .collect();
        apply(&mut lyrics, &analysis(&[(0, 2800)], &[]));
        assert_eq!(lyrics[0].begin, 0);
        assert_eq!(lyrics[0].end, 3000);
        let after: Vec<_> = lyrics[0]
            .syllables
            .iter()
            .map(|s| (s.begin, s.end))
            .collect();
        assert_eq!(before, after);
    }

    #[test]
    fn trims_a_long_edge_silence_down_to_the_voiced_part() {
        let mut lyrics = vec![line(0, 3000, "one two")];
        apply(&mut lyrics, &analysis(&[(0, 1400), (2600, 3000)], &[]));
        assert_eq!(lyrics[0].begin, 1400);
        assert_eq!(lyrics[0].end, 2600);
    }

    #[test]
    fn trims_a_long_tail_so_the_words_do_not_lag_behind_the_voice() {
        // Следующая строка начинается через две секунды после пения:
        // старый предел в 40% оставлял слова растянутыми и подсветка
        // отставала от голоса.
        let mut lyrics = vec![line(0, 5000, "стыдно стыдно стыдно мне")];
        apply(&mut lyrics, &analysis(&[(2500, 5000)], &[]));
        assert_eq!(lyrics[0].end, 2500);
        assert_eq!(lyrics[0].syllables.last().unwrap().end, 2500);
    }

    #[test]
    fn divides_repeated_words_by_their_attacks() {
        let mut lyrics = vec![line(0, 3000, "стыдно стыдно стыдно мне")];
        apply(&mut lyrics, &analysis(&[], &[100, 700, 1300, 1900]));
        let words = &lyrics[0].syllables;
        assert_eq!(words.len(), 4);
        assert_eq!(words[0].begin, 100);
        assert_eq!(words[1].begin, 700);
        assert_eq!(words[2].begin, 1300);
        assert_eq!(words[3].begin, 1900);
        assert_eq!(words[3].end, 3000);
    }

    #[test]
    fn follows_fast_repeated_words_less_than_120_ms_apart() {
        let mut lyrics = vec![line(0, 355, "да да да да")];
        apply(&mut lyrics, &analysis(&[], &[0, 90, 180, 270]));
        let starts: Vec<_> = lyrics[0].syllables.iter().map(|word| word.begin).collect();
        assert_eq!(starts, [0, 90, 180, 270]);
    }

    #[test]
    fn fast_word_alignment_drops_an_extra_beat_between_repeats() {
        let mut lyrics = vec![line(0, 355, "да да да да")];
        apply(&mut lyrics, &analysis(&[], &[0, 90, 135, 180, 270]));
        let starts: Vec<_> = lyrics[0].syllables.iter().map(|word| word.begin).collect();
        assert_eq!(starts, [0, 90, 180, 270]);
    }

    #[test]
    fn keeps_proportional_words_when_attacks_do_not_match_the_word_count() {
        let mut lyrics = vec![line(0, 3000, "стыдно стыдно стыдно мне")];
        apply(&mut lyrics, &analysis(&[], &[2000, 2200]));
        // Атак меньше, чем слов: раскладка остаётся расчётной по символам.
        assert_eq!(lyrics[0].syllables[1].begin, 875);
    }

    #[test]
    fn ad_libs_in_parentheses_do_not_take_a_word_sized_share() {
        assert_eq!(weight("стыдно "), 2);
        assert_eq!(weight("(уаоаоао) "), 1);
        assert_eq!(weight("уаааааа"), 4);
    }

    #[test]
    fn skips_an_internal_pause_and_keeps_words_inside_voiced_parts() {
        let mut lyrics = vec![line(0, 3000, "one two three")];
        apply(&mut lyrics, &analysis(&[(1200, 2000)], &[]));
        let line = &lyrics[0];
        assert!(line.syllables.len() >= 3);
        assert!(line
            .syllables
            .iter()
            .all(|s| s.end <= 1200 || s.begin >= 2000));
        assert_eq!(line.syllables.first().unwrap().begin, 0);
        assert_eq!(line.syllables.last().unwrap().end, 3000);
    }

    #[test]
    fn an_onset_near_a_pause_does_not_pull_words_into_it() {
        let mut lyrics = vec![line(0, 3000, "one two three")];
        apply(&mut lyrics, &analysis(&[(1200, 2000)], &[1650]));
        let words = &lyrics[0].syllables;
        assert_eq!(words[1].end, 1200);
        assert_eq!(words[2].begin, 2000);
    }

    #[test]
    fn trims_trailing_silence_when_the_line_already_starts_at_the_right_time() {
        let mut lyrics = vec![line(0, 3000, "one two")];
        apply(&mut lyrics, &analysis(&[(2300, 3000)], &[]));
        assert_eq!(lyrics[0].begin, 0);
        assert_eq!(lyrics[0].end, 2300);
        assert_eq!(lyrics[0].syllables.last().unwrap().end, 2300);
    }

    #[test]
    fn snaps_a_word_start_to_a_nearby_onset() {
        let mut lyrics = vec![line(0, 2000, "aa bb")];
        apply(&mut lyrics, &analysis(&[], &[1150]));
        let line = &lyrics[0];
        assert_eq!(line.syllables[1].begin, 1150);
        assert_eq!(line.syllables[0].end, 1150);
    }

    #[test]
    fn ignores_onsets_far_from_the_expected_word_start() {
        let mut lyrics = vec![line(0, 2000, "aa bb")];
        apply(&mut lyrics, &analysis(&[], &[600]));
        assert_ne!(lyrics[0].syllables[1].begin, 600);
        assert_eq!(lyrics[0].syllables[1].begin, 1200);
    }

    #[test]
    fn moves_a_word_boundary_to_a_quiet_gap_when_no_onset_is_near() {
        let mut lyrics = vec![line(0, 2000, "aa bb")];
        apply(&mut lyrics, &analysis_with_dips(&[], &[], &[1310]));
        assert_eq!(lyrics[0].syllables[1].begin, 1310);
        assert_eq!(lyrics[0].syllables[0].end, 1310);
    }

    #[test]
    fn ignores_dips_far_from_the_computed_word_boundary() {
        let mut lyrics = vec![line(0, 2000, "aa bb")];
        apply(&mut lyrics, &analysis_with_dips(&[], &[], &[800]));
        assert_eq!(lyrics[0].syllables[1].begin, 1200);
    }

    #[test]
    fn moves_the_line_start_to_a_nearby_onset() {
        let mut lyrics = vec![line(0, 3000, "aa bb")];
        apply(&mut lyrics, &analysis(&[], &[200]));
        assert_eq!(lyrics[0].begin, 200);
        assert_eq!(lyrics[0].syllables[0].begin, 200);
    }

    #[test]
    fn generates_line_timings_inside_voiced_parts() {
        let text = vec![
            "первая строка".to_string(),
            "вторая строка".to_string(),
            "третья строка".to_string(),
        ];
        let generated = generate(
            &text,
            &analysis(&[(0, 1000), (2000, 3000), (4000, 5000)], &[]),
            6000,
        );
        assert_eq!(generated.len(), 3);
        assert!(generated[0].begin >= 1000 && generated[0].end <= 2000);
        assert!(generated[1].begin >= 3000 && generated[1].end <= 4000);
        assert!(generated[2].begin >= 5000 && generated[2].end <= 6000);
        assert!(generated
            .windows(2)
            .all(|pair| pair[0].end <= pair[1].begin));
    }

    #[test]
    fn generates_even_timings_without_audio() {
        let text = vec![
            "первая".to_string(),
            "вторая".to_string(),
            "третья".to_string(),
        ];
        let generated = generate(&text, &analysis(&[], &[]), 0);
        assert_eq!(generated.len(), 3);
        assert_eq!(generated[0].begin, 0);
        assert_eq!(generated[1].begin, 3000);
        assert_eq!(generated[2].begin, 6000);
        assert_eq!(generated[2].end, 9000);
    }

    #[test]
    fn detects_silence_around_a_tone_in_a_wave_file() {
        let bytes = wave(&[(0.0, 1000, 0.0), (0.5, 1000, 1000.0), (0.0, 1000, 0.0)]);
        let spans = silences(bytes).unwrap();
        assert!(spans.len() >= 2, "тишина по краям: {spans:?}");
        assert_eq!(spans[0].0, 0);
        assert!(
            (900..=1100).contains(&spans[0].1),
            "конец тишины: {spans:?}"
        );
        let last = spans.last().unwrap();
        assert!((1900..=2100).contains(&last.0), "начало тишины: {spans:?}");
        assert_eq!(last.1, 3000);
    }

    #[test]
    fn file_backed_analysis_matches_the_memory_fallback() -> Result<()> {
        let bytes = wave(&[(0.0, 250, 0.0), (440.0, 1_200, 0.8), (0.0, 250, 0.0)]);
        let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        let through_file = analyze_download(bytes.as_slice(), Ok(temporary_audio_file(&target)?))?;
        let through_memory = analyze_download(
            bytes.as_slice(),
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
        )?;
        assert_eq!(
            serde_json::to_vec(&through_file)?,
            serde_json::to_vec(&through_memory)?
        );
        Ok(())
    }

    #[test]
    fn treats_a_bass_note_between_vocal_parts_as_silence() {
        let bytes = wave(&[(0.5, 1000, 1000.0), (1.0, 1000, 60.0), (0.5, 1000, 1000.0)]);
        let spans = silences(bytes).unwrap();
        assert!(
            spans
                .iter()
                .any(|&(from, to)| from <= 1100 && (from..to).contains(&1500)),
            "бас не должен считаться голосом: {spans:?}"
        );
    }

    #[test]
    fn marks_a_jump_after_a_quiet_run_as_an_onset() {
        let mut energies = vec![0.01f32; (1000 / WINDOW_MS) as usize];
        energies.extend(std::iter::repeat(0.2).take(10));
        let found = energy_onsets(&energies);
        assert_eq!(found, vec![1000]);
    }

    fn wave(parts: &[(f32, u64, f32)]) -> Vec<u8> {
        const RATE: u32 = 8000;
        let mut samples = Vec::new();
        for &(amplitude, ms, frequency) in parts {
            let count = RATE as u64 * ms / 1000;
            let step = 2.0 * std::f32::consts::PI * frequency / RATE as f32;
            for index in 0..count {
                let value = ((index as f32 * step).sin() * amplitude * 32_000.0) as i16;
                samples.push(value.to_le_bytes());
            }
        }
        let data: Vec<u8> = samples.into_iter().flatten().collect();
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&RATE.to_le_bytes());
        out.extend_from_slice(&(RATE * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        out
    }
}
