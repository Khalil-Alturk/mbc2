//! Command-line front end: the same pipeline as the window, for scripts and batch jobs.

use clap::Parser;
use mbc2::config::{self, Criteria, CutMode, Provider, Settings};
use mbc2::pipeline::{self, Event, Report};
use mbc2::segments::hms;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Parser)]
#[command(name = "mbc2-cli", version, about = "Find shots that match your criteria and cut them out.")]
struct Args {
    /// One or more video files.
    #[arg(required = true)]
    videos: Vec<PathBuf>,
    /// openrouter, typesafe or gemini (default: the one saved in the app, else openrouter).
    #[arg(long)]
    provider: Option<String>,
    /// API key. Otherwise the saved key, or OPENROUTER_API_KEY / TYPESAFE_API_KEY / GEMINI_API_KEY.
    #[arg(long)]
    key: Option<String>,
    /// Model name (default: the provider's default).
    #[arg(long)]
    model: Option<String>,
    /// Criteria JSON file (default: the criteria saved in the app, else the built-in ones).
    #[arg(long)]
    criteria: Option<PathBuf>,
    /// Write the report and stop; cut nothing.
    #[arg(long, conflicts_with = "cut_only")]
    detect_only: bool,
    /// Skip detection and cut the segments listed in the existing report.json.
    #[arg(long)]
    cut_only: bool,
    /// Save each flagged shot as a clip instead of removing it.
    #[arg(long)]
    extract: bool,
    /// Output file (or folder with --extract). Only with a single video.
    #[arg(short, long)]
    output: Option<PathBuf>,
    /// Parallel requests (default depends on the provider).
    #[arg(long)]
    workers: Option<usize>,
    /// Max CPU threads per ffmpeg process (0 = auto, half of logical cores).
    #[arg(long)]
    threads: Option<usize>,
    /// x264 quality, lower is better.
    #[arg(long)]
    crf: Option<u32>,
    /// Disable hardware GPU encoding and always encode on CPU (libx264).
    #[arg(long)]
    cpu_only: bool,
    /// Disable Hybrid Gemini video pre-screening and check every second directly.
    #[arg(long)]
    no_prescreen: bool,
    /// Print the built-in criteria as JSON and exit.
    #[arg(long, exclusive = true)]
    print_default_criteria: bool,
}

fn print_report(report: &Report) {
    println!(
        "{} of {} seconds flagged -> {} segment(s), {:.1}s in total",
        report.seconds_flagged,
        report.seconds_checked,
        report.segments.len(),
        report.total_flagged_time()
    );
    for s in &report.segments {
        let scores: Vec<String> = s.max_scores.iter().map(|(k, v)| format!("{k} {v:.2}")).collect();
        println!("  {} - {}  ({:.1}s)  {}  [{}]", s.start_time, s.end_time, s.end - s.start, scores.join(", "), s.reasons.join(", "));
    }
    if !report.seconds_refused_or_blocked.is_empty() {
        println!("Not answered by the model (flagged to be safe): {:?}", report.seconds_refused_or_blocked);
    }
    println!("Cost: ${:.4} ({} input tokens)", report.cost_usd, report.input_tokens);
}

fn main() {
    // `--print-default-criteria` has no video argument, so handle it before clap requires one.
    if std::env::args().any(|a| a == "--print-default-criteria") {
        println!("{}", serde_json::to_string_pretty(&Criteria::default()).unwrap());
        return;
    }
    let args = Args::parse();
    if let Err(e) = mbc2::ffmpeg::check_installed() {
        eprintln!("{e}");
        std::process::exit(1);
    }
    let mut settings = Settings::load();
    if let Some(id) = &args.provider {
        settings.provider = Provider::from_id(id).unwrap_or_else(|| {
            eprintln!("Unknown provider {id:?}. Use openrouter, typesafe or gemini.");
            std::process::exit(1);
        });
        settings.model.clear();
    }
    if let Some(key) = &args.key {
        *settings.key_mut(settings.provider) = key.clone();
    }
    if let Some(model) = &args.model {
        settings.model = model.clone();
    }
    if args.extract {
        settings.mode = CutMode::Extract;
    }
    if let Some(crf) = args.crf {
        settings.crf = crf;
    }
    if let Some(threads) = args.threads {
        settings.ffmpeg_threads = threads;
    }
    if args.cpu_only {
        settings.use_gpu = false;
    }
    if args.no_prescreen {
        settings.prescreen = false;
    }
    let criteria = match &args.criteria {
        Some(path) => Criteria::load(path).unwrap_or_else(|e| {
            eprintln!("{e}");
            std::process::exit(1);
        }),
        None => config::load_user_criteria(),
    };
    if args.output.is_some() && args.videos.len() > 1 {
        eprintln!("--output only works with a single video.");
        std::process::exit(1);
    }
    let workers = args.workers.unwrap_or(settings.provider.default_workers());

    let last = Mutex::new(-1i32);
    let listener = |event: Event| match event {
        Event::Stage(name) => {
            *last.lock().unwrap() = -1;
            println!("{name} ...");
        }
        Event::Progress(p) => {
            let tenth = (p * 10.0) as i32;
            let mut last = last.lock().unwrap();
            if tenth > *last {
                *last = tenth;
                print!("  {}%\r", tenth * 10);
                let _ = std::io::stdout().flush();
            }
        }
    };

    let mut failures = 0;
    for video in &args.videos {
        println!("\n== {}", video.display());
        let video = match std::path::absolute(video).and_then(|v| v.metadata().map(|_| v)) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("  {e}");
                failures += 1;
                continue;
            }
        };
        let work = pipeline::work_dir(&video);
        let report = if args.cut_only {
            Report::load(&work)
        } else {
            pipeline::detect(&video, &work, &criteria, &settings, workers, &listener)
        };
        let report = match report {
            Ok(r) => r,
            Err(e) => {
                eprintln!("  FAILED: {e}");
                failures += 1;
                continue;
            }
        };
        print_report(&report);
        println!("Report: {}", work.join("report.json").display());
        if !report.seconds_failed.is_empty() {
            eprintln!("  {} second(s) could not be checked. Run again to retry; nothing was cut.", report.seconds_failed.len());
            failures += 1;
            continue;
        }
        if args.detect_only {
            continue;
        }
        if report.segments.is_empty() {
            println!("Nothing to cut.");
            continue;
        }
        let ranges: Vec<_> = report.segments.iter().map(|s| s.range()).collect();
        match pipeline::cut(&video, &work, &ranges, &settings, args.output.as_deref(), &listener) {
            Ok(done) => match done.new_duration {
                Some(new) => println!("Done: {}  ({} -> {})", done.output.display(), hms(report.duration), hms(new)),
                None => println!("Done: {}", done.output.display()),
            },
            Err(e) => {
                eprintln!("  FAILED: {e}");
                failures += 1;
            }
        }
    }
    if failures > 0 {
        std::process::exit(2);
    }
}
