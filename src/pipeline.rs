//! Detect the shots to cut in one video, then cut them.

use crate::config::{Criteria, CutMode, Provider, Rule, Settings};
use crate::ffmpeg::{self, VideoInfo};
use crate::provider::{self, Answer, Status};
use crate::segments::{build_segments, hms, keep_ranges, merge_ranges, Range};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

pub enum Event {
    /// A new step started, e.g. "Checking 1467 seconds".
    Stage(String),
    /// Progress of the current step, 0..1.
    Progress(f32),
}

pub type Listener<'a> = &'a (dyn Fn(Event) + Sync);

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Row {
    second: u32,
    fingerprint: String,
    status: Status,
    scores: BTreeMap<String, f64>,
    tokens: u64,
    cost: f64,
    rechecked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct PrescreenRow {
    start_ms: u64,
    end_ms: u64,
    fingerprint: String,
    status: Status,
    scores: BTreeMap<String, f64>,
    tokens: u64,
    cost: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

const PRESCREEN_MIN_DURATION: f64 = 120.0;
const PRESCREEN_CHUNK_SECS: f64 = 240.0;
const PRESCREEN_MIN_SPLIT_SECS: f64 = 45.0;
const PRESCREEN_PAD_SECS: f64 = 2.0;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FlaggedFrame {
    pub time: f64,
    pub path: PathBuf,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Segment {
    pub start: f64,
    pub end: f64,
    pub start_time: String,
    pub end_time: String,
    /// Why it was flagged: rule names, "refused" or "blocked".
    pub reasons: Vec<String>,
    pub max_scores: BTreeMap<String, f64>,
    /// Sampled frames of the flagged seconds, for review.
    pub frames: Vec<FlaggedFrame>,
}

impl Segment {
    pub fn range(&self) -> Range {
        (self.start, self.end)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Report {
    pub video: PathBuf,
    pub duration: f64,
    pub provider: String,
    pub model: String,
    pub seconds_checked: u32,
    pub seconds_flagged: u32,
    /// Seconds the model declined to answer or the safety filter rejected (flagged to be safe).
    pub seconds_refused_or_blocked: Vec<u32>,
    /// Seconds that could not be checked at all. Nothing is cut while this is not empty.
    pub seconds_failed: Vec<u32>,
    pub input_tokens: u64,
    pub cost_usd: f64,
    pub segments: Vec<Segment>,
}

impl Report {
    pub fn total_flagged_time(&self) -> f64 {
        self.segments.iter().map(|s| s.end - s.start).sum()
    }

    pub fn load(work: &Path) -> Result<Report, String> {
        let path = work.join("report.json");
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// Where a video's cache, report and review frames live: `<video name>.mbc2/` next to it.
pub fn work_dir(video: &Path) -> PathBuf {
    let stem = video.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "video".into());
    video.with_file_name(format!("{stem}.mbc2"))
}

/// The cleaned copy: `<video name>.clean.mp4` next to the original.
pub fn clean_output(video: &Path) -> PathBuf {
    let stem = video.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "video".into());
    video.with_file_name(format!("{stem}.clean.mp4"))
}

fn fnv1a_hex(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a
    for byte in text.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Cached answers are reused only while the things that shape them stay the same.
fn fingerprint(criteria: &Criteria, settings: &Settings) -> String {
    let mut text = format!(
        "{}|{}|{}|{}|{}",
        settings.provider.id(),
        settings.model(),
        criteria.context,
        criteria.sampling.frames_per_second,
        criteria.sampling.width
    );
    for rule in criteria.active_rules() {
        text.push_str(&format!("|{}={}", rule.name, rule.statement));
    }
    fnv1a_hex(&text)
}

fn prescreen_fingerprint(criteria: &Criteria, settings: &Settings) -> String {
    let mut text = format!("prescreen|{}|{}|{}", settings.provider.id(), settings.model(), criteria.context);
    for rule in criteria.active_rules() {
        text.push_str(&format!("|{}={}", rule.name, rule.statement));
    }
    fnv1a_hex(&text)
}

/// Runs `job` over `items` on `workers` threads, handing each result to `each` as it arrives.
fn parallel_slice<I: Sync, O: Send>(
    items: &[I],
    workers: usize,
    job: &(dyn Fn(&I) -> O + Sync),
    mut each: impl FnMut(O),
) {
    let next = AtomicUsize::new(0);
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|scope| {
        for _ in 0..workers.max(1).min(items.len().max(1)) {
            let tx = tx.clone();
            let next = &next;
            scope.spawn(move || loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                let Some(item) = items.get(i) else { break };
                if tx.send(job(item)).is_err() {
                    break;
                }
            });
        }
        drop(tx);
        for result in rx {
            each(result);
        }
    });
}

/// Runs `job` over `items` on `workers` threads, handing each result to `each` as it arrives.
fn parallel<T: Send>(items: &[u32], workers: usize, job: &(dyn Fn(u32) -> T + Sync), each: impl FnMut(T)) {
    parallel_slice(items, workers, &|item| job(*item), each);
}

fn split_chunks(duration: f64, chunk_secs: f64) -> Vec<Range> {
    let mut chunks: Vec<Range> = Vec::new();
    let mut start = 0.0;
    while start < duration {
        let end = (start + chunk_secs).min(duration);
        if end - start < 0.5 && !chunks.is_empty() {
            if let Some(last) = chunks.last_mut() {
                last.1 = duration;
            }
            break;
        }
        chunks.push((start, end));
        start = end;
    }
    chunks
}

fn is_flagged(status: Status, scores: &BTreeMap<String, f64>, rules: &[&Rule]) -> bool {
    matches!(status, Status::Blocked | Status::Refused)
        || rules.iter().any(|r| scores.get(&r.name).copied().unwrap_or(0.0) >= r.threshold)
}

fn pad_and_merge_windows(leaves: &[Range], duration: f64, pad: f64) -> Vec<Range> {
    let padded: Vec<Range> = leaves.iter().map(|&(a, b)| ((a - pad).max(0.0), (b + pad).min(duration))).collect();
    merge_ranges(&padded, 0.0)
}

fn seconds_in_windows(total: u32, windows: &[Range]) -> Vec<u32> {
    (0..total)
        .filter(|&s| {
            let a = s as f64;
            let b = a + 1.0;
            windows.iter().any(|&(wa, wb)| a < wb && b > wa)
        })
        .collect()
}

/// Pre-screens a long video with low-res Gemini video chunks and recursive binary refinement.
/// Returns `(merged_padded_windows, total_tokens, total_cost)`.
fn prescreen_gemini(
    video: &Path,
    work: &Path,
    duration: f64,
    criteria: &Criteria,
    settings: &Settings,
    key: &str,
    model: &str,
    rules: &[&Rule],
    workers: usize,
    threads: usize,
    on: Listener,
) -> Result<(Vec<Range>, u64, f64), String> {
    let proxy = work.join("prescreen_proxy.mp4");
    on(Event::Stage("Building low-res proxy for Gemini pre-screen".into()));
    ffmpeg::make_prescreen_proxy(video, &proxy, threads, &|p| on(Event::Progress(p)))?;

    let ps_fp = prescreen_fingerprint(criteria, settings);
    let cache_path = work.join("prescreen.jsonl");
    let mut cache: BTreeMap<(u64, u64), PrescreenRow> = BTreeMap::new();
    if let Ok(text) = std::fs::read_to_string(&cache_path) {
        for row in text.lines().filter_map(|l| serde_json::from_str::<PrescreenRow>(l).ok()) {
            if row.fingerprint == ps_fp && row.status != Status::Error {
                cache.insert((row.start_ms, row.end_ms), row);
            }
        }
    }
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&cache_path)
        .map_err(|e| format!("{}: {e}", cache_path.display()))?;

    let chunks_dir = work.join("prescreen_chunks");
    std::fs::create_dir_all(&chunks_dir).map_err(|e| format!("{}: {e}", chunks_dir.display()))?;

    let mut queue = split_chunks(duration, PRESCREEN_CHUNK_SECS);
    let mut flagged_leaves: Vec<Range> = Vec::new();
    let mut total_tokens: u64 = 0;
    let mut total_cost: f64 = 0.0;
    let mut level = 0usize;

    let result = (|| -> Result<Vec<Range>, String> {
        while !queue.is_empty() {
            let stage = if level == 0 {
                format!("Pre-screening {} chunks with {model}", queue.len())
            } else {
                format!("Refining {} flagged chunk(s) with {model}", queue.len())
            };
            on(Event::Stage(stage));

            let to_query: Vec<(f64, f64, u64, u64)> = queue
                .iter()
                .filter_map(|&(start, end)| {
                    let start_ms = (start * 1000.0).round() as u64;
                    let end_ms = (end * 1000.0).round() as u64;
                    (!cache.contains_key(&(start_ms, end_ms))).then_some((start, end, start_ms, end_ms))
                })
                .collect();

            let mut done = queue.len() - to_query.len();
            if done > 0 {
                on(Event::Progress(done as f32 / queue.len() as f32));
            }
            if !to_query.is_empty() {
                let job = |&(start, end, start_ms, end_ms): &(f64, f64, u64, u64)| -> PrescreenRow {
                    let chunk_path = chunks_dir.join(format!("chunk_{start_ms}_{end_ms}.mp4"));
                    let answer = match ffmpeg::slice_proxy_chunk(&proxy, start, end - start, &chunk_path) {
                        Ok(()) => provider::ask_video(&provider::VideoRequest {
                            key,
                            model,
                            context: &criteria.context,
                            rules,
                            video: &chunk_path,
                        }),
                        Err(e) => Answer {
                            status: Status::Error,
                            scores: BTreeMap::new(),
                            tokens: 0,
                            cost: 0.0,
                            error: Some(e),
                        },
                    };
                    let _ = std::fs::remove_file(&chunk_path);
                    PrescreenRow {
                        start_ms,
                        end_ms,
                        fingerprint: ps_fp.clone(),
                        status: answer.status,
                        scores: answer.scores,
                        tokens: answer.tokens,
                        cost: answer.cost,
                        error: answer.error,
                    }
                };
                parallel_slice(&to_query, workers, &job, |row| {
                    let _ = writeln!(log, "{}", serde_json::to_string(&row).unwrap_or_default());
                    cache.insert((row.start_ms, row.end_ms), row);
                    done += 1;
                    on(Event::Progress(done as f32 / queue.len() as f32));
                });
            }

            let mut next_queue = Vec::new();
            for &(start, end) in &queue {
                let start_ms = (start * 1000.0).round() as u64;
                let end_ms = (end * 1000.0).round() as u64;
                let Some(row) = cache.get(&(start_ms, end_ms)) else {
                    return Err(format!("Missing pre-screen result for {:.1}s-{:.1}s.", start, end));
                };
                total_tokens += row.tokens;
                total_cost += row.cost;
                if row.status == Status::Error {
                    let msg = row.error.as_deref().unwrap_or("unknown error");
                    return Err(format!("Gemini pre-screen failed on {:.1}s-{:.1}s: {msg}", start, end));
                }
                if is_flagged(row.status, &row.scores, rules) {
                    if end - start > PRESCREEN_MIN_SPLIT_SECS {
                        let mid = (start + end) / 2.0;
                        next_queue.push((start, mid));
                        next_queue.push((mid, end));
                    } else {
                        flagged_leaves.push((start, end));
                    }
                }
            }
            queue = next_queue;
            level += 1;
        }
        Ok(pad_and_merge_windows(&flagged_leaves, duration, PRESCREEN_PAD_SECS))
    })();

    let _ = std::fs::remove_dir_all(&chunks_dir);
    let windows = result?;
    Ok((windows, total_tokens, total_cost))
}

fn to_row(second: u32, fingerprint: &str, answer: Answer) -> Row {
    Row {
        second,
        fingerprint: fingerprint.to_string(),
        status: answer.status,
        scores: answer.scores,
        tokens: answer.tokens,
        cost: answer.cost,
        rechecked: false,
        error: answer.error,
    }
}

/// Scores every second of the video and writes `report.json` in `work`.
pub fn detect(
    video: &Path,
    work: &Path,
    criteria: &Criteria,
    settings: &Settings,
    workers: usize,
    on: Listener,
) -> Result<Report, String> {
    criteria.validate()?;
    let key = settings.key(settings.provider);
    if key.is_empty() {
        return Err(format!("No API key for {}.", settings.provider.label()));
    }
    let model = settings.model();
    std::fs::create_dir_all(work).map_err(|e| format!("{}: {e}", work.display()))?;
    let info = ffmpeg::probe(video)?;
    let fps = criteria.sampling.frames_per_second;
    let threads = ffmpeg::resolve_threads(settings.ffmpeg_threads);
    let rules = criteria.active_rules();

    let mut prescreen_tokens: u64 = 0;
    let mut prescreen_cost: f64 = 0.0;
    let prescreen_windows = if settings.provider == Provider::Gemini
        && settings.prescreen
        && info.duration > PRESCREEN_MIN_DURATION
    {
        let (windows, tokens, cost) = prescreen_gemini(
            video,
            work,
            info.duration,
            criteria,
            settings,
            &key,
            &model,
            &rules,
            workers,
            threads,
            on,
        )?;
        prescreen_tokens = tokens;
        prescreen_cost = cost;
        if windows.is_empty() {
            let report = Report {
                video: video.to_path_buf(),
                duration: info.duration,
                provider: settings.provider.id().into(),
                model,
                seconds_checked: 0,
                seconds_flagged: 0,
                seconds_refused_or_blocked: Vec::new(),
                seconds_failed: Vec::new(),
                input_tokens: prescreen_tokens,
                cost_usd: (prescreen_cost * 100_000.0).round() / 100_000.0,
                segments: Vec::new(),
            };
            let text = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
            std::fs::write(work.join("report.json"), text).map_err(|e| e.to_string())?;
            return Ok(report);
        }
        Some(windows)
    } else {
        None
    };

    on(Event::Stage("Reading the video".into()));
    let shots = ffmpeg::extract_frames(
        video,
        work,
        fps,
        criteria.sampling.width,
        criteria.cutting.scene_threshold,
        info.duration,
        threads,
        &|p| on(Event::Progress(p)),
    )?;
    let frames_dir = work.join("frames");
    let frame_count = std::fs::read_dir(&frames_dir).map(|rd| rd.count()).unwrap_or(0) as u32;
    let total = frame_count.div_ceil(fps);
    if total == 0 {
        return Err("ffmpeg produced no frames.".into());
    }
    let candidate_seconds: Vec<u32> = match &prescreen_windows {
        Some(windows) => seconds_in_windows(total, windows),
        None => (0..total).collect(),
    };

    let fp = fingerprint(criteria, settings);
    let results_path = work.join("results.jsonl");
    let mut rows: BTreeMap<u32, Row> = BTreeMap::new();
    if let Ok(text) = std::fs::read_to_string(&results_path) {
        for row in text.lines().filter_map(|l| serde_json::from_str::<Row>(l).ok()) {
            if row.fingerprint == fp && row.status != Status::Error {
                rows.insert(row.second, row);
            }
        }
    }
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&results_path)
        .map_err(|e| format!("{}: {e}", results_path.display()))?;

    let frames_of = |second: u32| -> Vec<PathBuf> {
        (0..fps).map(|i| ffmpeg::frame_path(&frames_dir, second, i, fps)).filter(|p| p.exists()).collect()
    };
    let ask = |frames: &[PathBuf], detailed: bool| {
        provider::ask(&provider::Request {
            provider: settings.provider,
            key: &key,
            model: &model,
            context: &criteria.context,
            rules: &rules,
            frames,
            detailed,
        })
    };

    // Pass 1: candidate seconds, small frames.
    let todo: Vec<u32> = candidate_seconds.iter().copied().filter(|s| !rows.contains_key(s)).collect();
    let checked_count = candidate_seconds.len();
    on(Event::Stage(format!("Checking {checked_count} seconds with {model}")));
    let mut done = checked_count - todo.len();
    if done > 0 && checked_count > 0 {
        on(Event::Progress(done as f32 / checked_count as f32));
    }
    parallel(&todo, workers, &|s| to_row(s, &fp, ask(&frames_of(s), false)), |row| {
        let _ = writeln!(log, "{}", serde_json::to_string(&row).unwrap_or_default());
        rows.insert(row.second, row);
        done += 1;
        on(Event::Progress(done as f32 / checked_count.max(1) as f32));
    });

    // Pass 2: borderline seconds again, larger frames one at a time, keep the highest score.
    let (low, high) = criteria.sampling.recheck_band;
    let borderline: Vec<u32> = candidate_seconds
        .iter()
        .copied()
        .filter(|s| {
            rows.get(s)
                .is_some_and(|r| r.status == Status::Ok && !r.rechecked && r.scores.values().any(|v| *v >= low && *v < high))
        })
        .collect();
    if !borderline.is_empty() {
        on(Event::Stage(format!("Rechecking {} borderline seconds", borderline.len())));
        let snapshot = rows.clone();
        let mut done = 0usize;
        let recheck = |s: u32| -> Row {
            let mut row = snapshot[&s].clone();
            for frame in ffmpeg::hires_frames(video, work, s, fps, criteria.sampling.recheck_width, threads) {
                let again = ask(&[frame], true);
                row.tokens += again.tokens;
                row.cost += again.cost;
                match again.status {
                    Status::Error => continue,
                    Status::Blocked => row.status = Status::Blocked,
                    _ => {}
                }
                for (name, score) in again.scores {
                    let best = row.scores.entry(name).or_insert(0.0);
                    *best = best.max(score);
                }
            }
            row.rechecked = true;
            row
        };
        parallel(&borderline, workers, &recheck, |row| {
            let _ = writeln!(log, "{}", serde_json::to_string(&row).unwrap_or_default());
            rows.insert(row.second, row);
            done += 1;
            on(Event::Progress(done as f32 / borderline.len() as f32));
        });
    }

    // Decide.
    let mut flagged: Vec<u32> = Vec::new();
    let mut reasons: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    let mut unanswered = Vec::new();
    let mut failed = Vec::new();
    for &second in &candidate_seconds {
        let Some(row) = rows.get(&second) else {
            failed.push(second);
            continue;
        };
        if row.status == Status::Error {
            failed.push(second);
            continue;
        }
        let mut why: Vec<String> = rules
            .iter()
            .filter(|r| row.scores.get(&r.name).copied().unwrap_or(0.0) >= r.threshold)
            .map(|r| r.name.clone())
            .collect();
        // No answer is never treated as clean.
        match row.status {
            Status::Refused => why.push("refused".into()),
            Status::Blocked => why.push("blocked".into()),
            _ => {}
        }
        if row.status != Status::Ok {
            unanswered.push(second);
        }
        if !why.is_empty() {
            flagged.push(second);
            reasons.insert(second, why);
        }
    }

    let cutting = &criteria.cutting;
    let no_shots: Vec<f64> = Vec::new();
    let ranges = build_segments(
        &flagged,
        info.duration,
        cutting.padding,
        cutting.merge_gap,
        if cutting.snap_to_shots { &shots } else { &no_shots },
        cutting.snap_window,
        1.0 / fps as f64,
    );
    let segments: Vec<Segment> = ranges
        .iter()
        .map(|&(start, end)| {
            let inside: Vec<u32> =
                flagged.iter().copied().filter(|s| (*s as f64) < end && (*s as f64 + 1.0) > start).collect();
            let mut why: Vec<String> = inside.iter().flat_map(|s| reasons[s].clone()).collect();
            why.sort();
            why.dedup();
            let mut max_scores = BTreeMap::new();
            for s in &inside {
                for (name, score) in &rows[s].scores {
                    if why.contains(name) {
                        let best = max_scores.entry(name.clone()).or_insert(0.0f64);
                        *best = best.max(*score);
                    }
                }
            }
            let frames = inside
                .iter()
                .flat_map(|s| {
                    (0..fps).map(move |i| (*s, i)).filter_map(|(s, i)| {
                        let path = ffmpeg::frame_path(&frames_dir, s, i, fps);
                        path.exists().then(|| FlaggedFrame { time: s as f64 + i as f64 / fps as f64, path })
                    })
                })
                .collect();
            Segment { start, end, start_time: hms(start), end_time: hms(end), reasons: why, max_scores, frames }
        })
        .collect();

    let frame_tokens: u64 = candidate_seconds.iter().filter_map(|s| rows.get(s)).map(|r| r.tokens).sum();
    let frame_cost: f64 = candidate_seconds.iter().filter_map(|s| rows.get(s)).map(|r| r.cost).sum();
    let report = Report {
        video: video.to_path_buf(),
        duration: info.duration,
        provider: settings.provider.id().into(),
        model,
        seconds_checked: checked_count as u32,
        seconds_flagged: flagged.len() as u32,
        seconds_refused_or_blocked: unanswered,
        seconds_failed: failed,
        input_tokens: prescreen_tokens + frame_tokens,
        cost_usd: ((prescreen_cost + frame_cost) * 100_000.0).round() / 100_000.0,
        segments,
    };
    let text = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    std::fs::write(work.join("report.json"), text).map_err(|e| e.to_string())?;
    Ok(report)
}

pub struct CutResult {
    /// The cleaned video (remove) or the clips folder (extract).
    pub output: PathBuf,
    pub seconds_removed: f64,
    pub new_duration: Option<f64>,
}

/// Cuts `segments` from `video`. The original file is never modified.
pub fn cut(
    video: &Path,
    work: &Path,
    segments: &[Range],
    settings: &Settings,
    output: Option<&Path>,
    on: Listener,
) -> Result<CutResult, String> {
    let info: VideoInfo = ffmpeg::probe(video)?;
    let cut = merge_ranges(segments, 0.0);
    if cut.is_empty() {
        return Err("Nothing to cut.".into());
    }
    let removed: f64 = cut.iter().map(|(a, b)| b - a).sum();
    let threads = ffmpeg::resolve_threads(settings.ffmpeg_threads);
    let encoder = ffmpeg::active_encoder(settings.use_gpu);
    let progress = |p: f32| on(Event::Progress(p));
    match settings.mode {
        CutMode::Remove => {
            let output = output.map(Path::to_path_buf).unwrap_or_else(|| clean_output(video));
            let same = std::fs::canonicalize(&output).ok() == std::fs::canonicalize(video).ok() && output.exists();
            if same {
                return Err("The output would overwrite the original video.".into());
            }
            if keep_ranges(&cut, info.duration).is_empty() {
                return Err("Every second of the video is flagged; nothing would be left.".into());
            }
            on(Event::Stage(format!("Cutting {} segment(s) with {encoder}", cut.len())));
            ffmpeg::render_removed(
                video,
                &output,
                &cut,
                info,
                settings.crf,
                &settings.preset,
                threads,
                settings.use_gpu,
                &progress,
            )?;
            let new_duration = ffmpeg::probe(&output).ok().map(|i| i.duration);
            Ok(CutResult { output, seconds_removed: removed, new_duration })
        }
        CutMode::Extract => {
            let out_dir = output.map(Path::to_path_buf).unwrap_or_else(|| work.join("clips"));
            on(Event::Stage(format!("Saving {} clip(s) with {encoder}", cut.len())));
            ffmpeg::render_clips(
                video,
                &out_dir,
                &cut,
                info,
                settings.crf,
                &settings.preset,
                threads,
                settings.use_gpu,
                &progress,
            )?;
            Ok(CutResult { output: out_dir, seconds_removed: removed, new_duration: None })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Provider;

    #[test]
    fn fingerprint_changes_with_what_shapes_the_answers() {
        let criteria = Criteria::default();
        let settings = Settings::default();
        let base = fingerprint(&criteria, &settings);
        assert_eq!(base, fingerprint(&criteria, &settings));

        let mut c = criteria.clone();
        c.rules[0].statement.push_str(" Also underwear.");
        assert_ne!(base, fingerprint(&c, &settings));

        let mut s = settings.clone();
        s.provider = Provider::Gemini;
        assert_ne!(base, fingerprint(&criteria, &s));

        // Thresholds and cutting settings only change the decision, not the answers.
        let mut c = criteria.clone();
        c.rules[0].threshold = 0.9;
        c.cutting.padding = 3.0;
        assert_eq!(base, fingerprint(&c, &settings));
    }

    #[test]
    fn parallel_returns_every_result() {
        let items: Vec<u32> = (0..50).collect();
        let mut seen = Vec::new();
        parallel(&items, 6, &|x| x * 2, |r| seen.push(r));
        seen.sort();
        assert_eq!(seen, items.iter().map(|x| x * 2).collect::<Vec<_>>());
    }

    #[test]
    fn output_paths_sit_next_to_the_video() {
        let v = Path::new("dir").join("My Movie.mkv");
        assert_eq!(work_dir(&v), Path::new("dir").join("My Movie.mbc2"));
        assert_eq!(clean_output(&v), Path::new("dir").join("My Movie.clean.mp4"));
    }

    #[test]
    fn split_chunks_covers_duration_without_tiny_tail() {
        assert_eq!(split_chunks(500.0, 240.0), vec![(0.0, 240.0), (240.0, 480.0), (480.0, 500.0)]);
        assert_eq!(split_chunks(480.2, 240.0), vec![(0.0, 240.0), (240.0, 480.2)]);
    }

    #[test]
    fn pad_and_merge_windows_clamps_and_merges() {
        let merged = pad_and_merge_windows(&[(1.0, 30.0), (31.5, 60.0), (99.0, 100.0)], 100.0, 2.0);
        assert_eq!(merged, vec![(0.0, 62.0), (97.0, 100.0)]);
    }

    #[test]
    fn seconds_in_windows_selects_overlapping_seconds() {
        assert_eq!(seconds_in_windows(10, &[(2.5, 4.1)]), vec![2, 3, 4]);
        assert_eq!(seconds_in_windows(10, &[(0.0, 2.0), (8.0, 10.0)]), vec![0, 1, 8, 9]);
    }

    #[test]
    fn is_flagged_treats_blocked_and_refused_as_flagged() {
        let criteria = Criteria::default();
        let rules = criteria.active_rules();
        let empty = BTreeMap::new();
        assert!(is_flagged(Status::Blocked, &empty, &rules));
        assert!(is_flagged(Status::Refused, &empty, &rules));
        assert!(!is_flagged(Status::Ok, &empty, &rules));

        let mut hit = BTreeMap::new();
        hit.insert("nudity".to_string(), 0.35);
        assert!(is_flagged(Status::Ok, &hit, &rules));
    }
}
