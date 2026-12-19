//! Detect the shots to cut in one video, then cut them.

use crate::config::{Criteria, CutMode, Settings};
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
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a
    for byte in text.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Runs `job` over `items` on `workers` threads, handing each result to `each` as it arrives.
fn parallel<T: Send>(items: &[u32], workers: usize, job: &(dyn Fn(u32) -> T + Sync), mut each: impl FnMut(T)) {
    let next = AtomicUsize::new(0);
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|scope| {
        for _ in 0..workers.max(1).min(items.len().max(1)) {
            let tx = tx.clone();
            let next = &next;
            scope.spawn(move || loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                let Some(item) = items.get(i) else { break };
                if tx.send(job(*item)).is_err() {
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

    let rules = criteria.active_rules();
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

    // Pass 1: every second, small frames.
    let todo: Vec<u32> = (0..total).filter(|s| !rows.contains_key(s)).collect();
    on(Event::Stage(format!("Checking {total} seconds with {model}")));
    let mut done = total as usize - todo.len();
    parallel(&todo, workers, &|s| to_row(s, &fp, ask(&frames_of(s), false)), |row| {
        let _ = writeln!(log, "{}", serde_json::to_string(&row).unwrap_or_default());
        rows.insert(row.second, row);
        done += 1;
        on(Event::Progress(done as f32 / total as f32));
    });

    // Pass 2: borderline seconds again, larger frames one at a time, keep the highest score.
    let (low, high) = criteria.sampling.recheck_band;
    let borderline: Vec<u32> = rows
        .values()
        .filter(|r| r.status == Status::Ok && !r.rechecked && r.scores.values().any(|v| *v >= low && *v < high))
        .map(|r| r.second)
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
    for second in 0..total {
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

    let report = Report {
        video: video.to_path_buf(),
        duration: info.duration,
        provider: settings.provider.id().into(),
        model,
        seconds_checked: total,
        seconds_flagged: flagged.len() as u32,
        seconds_refused_or_blocked: unanswered,
        seconds_failed: failed,
        input_tokens: rows.values().map(|r| r.tokens).sum(),
        cost_usd: (rows.values().map(|r| r.cost).sum::<f64>() * 100_000.0).round() / 100_000.0,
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
            on(Event::Stage(format!("Cutting {} segment(s) out", cut.len())));
            ffmpeg::render_removed(video, &output, &cut, info, settings.crf, &settings.preset, threads, &progress)?;
            let new_duration = ffmpeg::probe(&output).ok().map(|i| i.duration);
            Ok(CutResult { output, seconds_removed: removed, new_duration })
        }
        CutMode::Extract => {
            let out_dir = output.map(Path::to_path_buf).unwrap_or_else(|| work.join("clips"));
            on(Event::Stage(format!("Saving {} clip(s)", cut.len())));
            ffmpeg::render_clips(video, &out_dir, &cut, info, settings.crf, &settings.preset, threads, &progress)?;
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
}
