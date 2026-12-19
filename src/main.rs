//! mbc2 window: pick videos, pick a provider, review what was found, cut.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui::{self, Color32, RichText};
use mbc2::config::{self, Criteria, CutMode, Provider, Rule, Settings};
use mbc2::pipeline::{self, Event, Report};
use mbc2::segments::{hms, Range};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Mutex;

const VIDEO_EXTENSIONS: [&str; 9] = ["mp4", "mkv", "mov", "avi", "webm", "m4v", "ts", "flv", "wmv"];
/// Most frames shown per segment in the review screen.
const MAX_FRAMES_SHOWN: usize = 24;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Queued,
    Detecting,
    NeedsReview,
    WaitingToCut,
    Cutting,
    Done,
    Clean,
    Skipped,
    Failed,
}

struct Job {
    id: u64,
    path: PathBuf,
    state: State,
    stage: String,
    progress: f32,
    message: String,
    report: Option<Report>,
    /// One flag per segment: cut it or not.
    selected: Vec<bool>,
}

enum Task {
    Detect { id: u64, path: PathBuf, criteria: Criteria, settings: Settings },
    Cut { id: u64, path: PathBuf, ranges: Vec<Range>, settings: Settings },
}

enum Msg {
    Started(u64, State),
    Stage(u64, String),
    Progress(u64, f32),
    Detected(u64, Result<Report, String>),
    CutDone(u64, Result<String, String>),
}

/// The single background worker: videos are processed one after another.
fn worker(tasks: Receiver<Task>, out: Sender<Msg>, ctx: egui::Context) {
    for task in tasks {
        let (id, state) = match &task {
            Task::Detect { id, .. } => (*id, State::Detecting),
            Task::Cut { id, .. } => (*id, State::Cutting),
        };
        let send = Mutex::new(out.clone());
        let post = |msg: Msg| {
            let urgent = !matches!(msg, Msg::Progress(_, _));
            let _ = send.lock().unwrap().send(msg);
            if urgent {
                ctx.request_repaint();
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        };
        post(Msg::Started(id, state));
        let listener = |event: Event| match event {
            Event::Stage(name) => post(Msg::Stage(id, name)),
            Event::Progress(p) => post(Msg::Progress(id, p)),
        };
        match task {
            Task::Detect { path, criteria, settings, .. } => {
                let work = pipeline::work_dir(&path);
                let workers = settings.provider.default_workers();
                let result = pipeline::detect(&path, &work, &criteria, &settings, workers, &listener);
                post(Msg::Detected(id, result));
            }
            Task::Cut { path, ranges, settings, .. } => {
                let work = pipeline::work_dir(&path);
                let result = pipeline::cut(&path, &work, &ranges, &settings, None, &listener).map(|done| {
                    match done.new_duration {
                        Some(new) => format!(
                            "Saved {} ({:.1}s removed, now {})",
                            done.output.file_name().unwrap_or_default().to_string_lossy(),
                            done.seconds_removed,
                            &hms(new)[..8]
                        ),
                        None => format!("Clips saved in {}", done.output.display()),
                    }
                });
                post(Msg::CutDone(id, result));
            }
        }
    }
}

struct App {
    settings: Settings,
    criteria: Criteria,
    jobs: Vec<Job>,
    next_id: u64,
    tasks: Sender<Task>,
    inbox: Receiver<Msg>,
    reviewing: Option<u64>,
    show_criteria: bool,
    show_key: bool,
    notice: String,
    ffmpeg_error: Option<String>,
    hw_encoder: Option<&'static str>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, videos: Vec<PathBuf>, start: bool) -> App {
        egui_extras::install_image_loaders(&cc.egui_ctx);
        let (tasks, task_rx) = mpsc::channel();
        let (msg_tx, inbox) = mpsc::channel();
        let ctx = cc.egui_ctx.clone();
        std::thread::spawn(move || worker(task_rx, msg_tx, ctx));
        let ffmpeg_error = mbc2::ffmpeg::check_installed().err();
        let hw_encoder = if ffmpeg_error.is_none() { mbc2::ffmpeg::detect_hw_encoder() } else { None };
        let mut app = App {
            settings: Settings::load(),
            criteria: config::load_user_criteria(),
            jobs: Vec::new(),
            next_id: 1,
            tasks,
            inbox,
            reviewing: None,
            show_criteria: false,
            show_key: false,
            notice: String::new(),
            ffmpeg_error,
            hw_encoder,
        };
        app.add_videos(videos);
        if start && app.ffmpeg_error.is_none() {
            app.start();
        }
        app
    }

    fn add_videos(&mut self, paths: Vec<PathBuf>) {
        for path in paths {
            let is_video = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| VIDEO_EXTENSIONS.contains(&e.to_lowercase().as_str()));
            if is_video && !self.jobs.iter().any(|j| j.path == path) {
                self.jobs.push(Job {
                    id: self.next_id,
                    path,
                    state: State::Queued,
                    stage: String::new(),
                    progress: 0.0,
                    message: String::new(),
                    report: None,
                    selected: Vec::new(),
                });
                self.next_id += 1;
            }
        }
    }

    fn job_mut(&mut self, id: u64) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|j| j.id == id)
    }

    fn busy(&self) -> bool {
        self.jobs.iter().any(|j| matches!(j.state, State::Detecting | State::Cutting | State::WaitingToCut))
            || self.jobs.iter().any(|j| j.state == State::Queued && !j.stage.is_empty())
    }

    fn start(&mut self) {
        if let Err(e) = self.criteria.validate() {
            self.notice = format!("Criteria: {e}");
            return;
        }
        if self.settings.key(self.settings.provider).is_empty() {
            self.notice = format!("Enter your {} API key first.", self.settings.provider.label());
            return;
        }
        self.notice.clear();
        let _ = self.settings.save();
        for job in &mut self.jobs {
            if matches!(job.state, State::Queued | State::Failed) && job.stage.is_empty() {
                job.state = State::Queued;
                job.stage = "Waiting".into();
                job.message.clear();
                let _ = self.tasks.send(Task::Detect {
                    id: job.id,
                    path: job.path.clone(),
                    criteria: self.criteria.clone(),
                    settings: self.settings.clone(),
                });
            }
        }
    }

    fn queue_cut(&mut self, id: u64) {
        let settings = self.settings.clone();
        let tasks = self.tasks.clone();
        if let Some(job) = self.job_mut(id) {
            let ranges: Vec<Range> = job
                .report
                .iter()
                .flat_map(|r| r.segments.iter())
                .zip(&job.selected)
                .filter(|(_, keep)| **keep)
                .map(|(s, _)| s.range())
                .collect();
            if ranges.is_empty() {
                job.state = State::Skipped;
                job.message = "Kept as it is".into();
                return;
            }
            job.state = State::WaitingToCut;
            job.stage = "Waiting to cut".into();
            job.progress = 0.0;
            let _ = tasks.send(Task::Cut { id, path: job.path.clone(), ranges, settings });
        }
    }

    fn handle_messages(&mut self) {
        while let Ok(msg) = self.inbox.try_recv() {
            match msg {
                Msg::Started(id, state) => {
                    if let Some(job) = self.job_mut(id) {
                        job.state = state;
                        job.progress = 0.0;
                    }
                }
                Msg::Stage(id, stage) => {
                    if let Some(job) = self.job_mut(id) {
                        job.stage = stage;
                        job.progress = 0.0;
                    }
                }
                Msg::Progress(id, p) => {
                    if let Some(job) = self.job_mut(id) {
                        job.progress = p;
                    }
                }
                Msg::Detected(id, result) => {
                    let review = self.settings.review_before_cut;
                    let mut cut_now = false;
                    let mut open_review = false;
                    if let Some(job) = self.job_mut(id) {
                        job.stage.clear();
                        match result {
                            Err(e) => {
                                job.state = State::Failed;
                                job.message = e;
                            }
                            Ok(report) if !report.seconds_failed.is_empty() => {
                                job.state = State::Failed;
                                job.message = format!(
                                    "{} second(s) could not be checked. Press Start to retry; nothing was cut.",
                                    report.seconds_failed.len()
                                );
                            }
                            Ok(report) if report.segments.is_empty() => {
                                job.state = State::Clean;
                                job.message = format!("Nothing found (${:.3})", report.cost_usd);
                            }
                            Ok(report) => {
                                job.message = format!(
                                    "{} segment(s), {:.1}s flagged (${:.3})",
                                    report.segments.len(),
                                    report.total_flagged_time(),
                                    report.cost_usd
                                );
                                job.selected = vec![true; report.segments.len()];
                                job.report = Some(report);
                                job.state = State::NeedsReview;
                                cut_now = !review;
                                open_review = review;
                            }
                        }
                    }
                    if cut_now {
                        self.queue_cut(id);
                    }
                    // Bring the frames up as soon as a video is ready, unless the user is busy elsewhere.
                    if open_review && self.reviewing.is_none() && !self.show_criteria {
                        self.reviewing = Some(id);
                    }
                }
                Msg::CutDone(id, result) => {
                    if let Some(job) = self.job_mut(id) {
                        job.stage.clear();
                        match result {
                            Ok(text) => {
                                job.state = State::Done;
                                job.message = text;
                            }
                            Err(e) => {
                                job.state = State::Failed;
                                job.message = e;
                            }
                        }
                    }
                }
            }
        }
    }

    fn provider_section(&mut self, ui: &mut egui::Ui) {
        ui.heading("1. Model");
        ui.horizontal(|ui| {
            ui.label("Provider");
            let before = self.settings.provider;
            egui::ComboBox::from_id_salt("provider").selected_text(before.label()).show_ui(ui, |ui| {
                for p in Provider::ALL {
                    ui.selectable_value(&mut self.settings.provider, p, p.label());
                }
            });
            if self.settings.provider != before {
                self.settings.model.clear();
            }
        });
        let provider = self.settings.provider;
        ui.horizontal(|ui| {
            ui.label("API key  ");
            let show = self.show_key;
            ui.add(
                egui::TextEdit::singleline(self.settings.key_mut(provider))
                    .password(!show)
                    .desired_width(360.0)
                    .hint_text(format!("or set {}", provider.env_var())),
            );
            ui.checkbox(&mut self.show_key, "Show");
        });
        ui.horizontal(|ui| {
            ui.label("Model     ");
            ui.add(
                egui::TextEdit::singleline(&mut self.settings.model)
                    .desired_width(240.0)
                    .hint_text(provider.default_model()),
            );
        });
        let (url, note) = match provider {
            Provider::OpenRouter => ("https://openrouter.ai/settings/keys", "Jev through OpenRouter. The combination this app was tuned on."),
            Provider::TypeSafe => ("https://console.typesafe.ai/", "Jev directly from TypeSafe. Written from their docs; not yet tested with a real key."),
            Provider::Gemini => ("https://aistudio.google.com/api-keys", "Gemini Decision 2. Its safety filter refuses some frames; those are flagged for review."),
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(note).small().weak());
            ui.hyperlink_to(RichText::new("Get a key").small(), url);
        });
    }

    fn videos_section(&mut self, ui: &mut egui::Ui) {
        ui.heading("2. Videos");
        ui.horizontal(|ui| {
            if ui.button("Add videos…").clicked() {
                if let Some(paths) = rfd::FileDialog::new().add_filter("Video", &VIDEO_EXTENSIONS).pick_files() {
                    self.add_videos(paths);
                }
            }
            if ui.button("Clear finished").clicked() {
                self.jobs.retain(|j| !matches!(j.state, State::Done | State::Clean | State::Skipped));
            }
            ui.label(RichText::new("or drop files on this window").small().weak());
        });
        let mut review = None;
        let mut remove = None;
        egui::ScrollArea::vertical().max_height(220.0).auto_shrink([false, true]).show(ui, |ui| {
            if self.jobs.is_empty() {
                ui.label(RichText::new("No videos yet.").weak());
            }
            for job in &self.jobs {
                ui.horizontal(|ui| {
                    let name = job.path.file_name().unwrap_or_default().to_string_lossy().to_string();
                    ui.label(RichText::new(name).strong()).on_hover_text(job.path.display().to_string());
                    let (text, color) = match job.state {
                        State::Queued if job.stage.is_empty() => ("Ready".to_string(), Color32::GRAY),
                        State::Queued | State::WaitingToCut => (job.stage.clone(), Color32::GRAY),
                        State::Detecting | State::Cutting => (job.stage.clone(), Color32::LIGHT_BLUE),
                        State::NeedsReview => (format!("Review needed: {}", job.message), Color32::YELLOW),
                        State::Done => (job.message.clone(), Color32::LIGHT_GREEN),
                        State::Clean | State::Skipped => (job.message.clone(), Color32::LIGHT_GREEN),
                        State::Failed => (format!("Failed: {}", job.message), Color32::LIGHT_RED),
                    };
                    ui.label(RichText::new(text).color(color));
                    if matches!(job.state, State::Detecting | State::Cutting) {
                        ui.add(egui::ProgressBar::new(job.progress).desired_width(140.0).show_percentage());
                    }
                    if job.state == State::NeedsReview && ui.button("Review").clicked() {
                        review = Some(job.id);
                    }
                    let idle = !matches!(job.state, State::Detecting | State::Cutting | State::WaitingToCut)
                        && !(job.state == State::Queued && !job.stage.is_empty());
                    if idle && ui.small_button("Remove").clicked() {
                        remove = Some(job.id);
                    }
                });
            }
        });
        if let Some(id) = review {
            self.reviewing = Some(id);
        }
        if let Some(id) = remove {
            self.jobs.retain(|j| j.id != id);
        }
    }

    fn options_section(&mut self, ui: &mut egui::Ui) {
        ui.heading("3. Options");
        ui.horizontal(|ui| {
            ui.label("After detection:");
            ui.radio_value(&mut self.settings.review_before_cut, true, "Show me the frames first");
            ui.radio_value(&mut self.settings.review_before_cut, false, "Cut right away");
        });
        ui.horizontal(|ui| {
            ui.label("Flagged shots:   ");
            ui.radio_value(&mut self.settings.mode, CutMode::Remove, "Remove them (new file, original untouched)");
            ui.radio_value(&mut self.settings.mode, CutMode::Extract, "Save them as clips");
        });
        ui.horizontal(|ui| {
            let gpu_label = match self.hw_encoder {
                Some(enc) => format!("Use GPU if available ({enc})"),
                None => "Use GPU if available (CPU fallback)".to_string(),
            };
            ui.checkbox(&mut self.settings.use_gpu, gpu_label);
            if self.settings.provider == Provider::Gemini {
                ui.checkbox(&mut self.settings.prescreen, "Fast video pre-screen (Gemini)");
            }
        });
        ui.horizontal(|ui| {
            if ui.button("Edit criteria…").clicked() {
                self.show_criteria = true;
            }
            let names: Vec<&str> = self.criteria.active_rules().iter().map(|r| r.name.as_str()).collect();
            ui.label(RichText::new(format!("Looking for: {}", names.join(", "))).weak());
        });
    }

    fn criteria_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_criteria;
        egui::Window::new("Criteria").open(&mut open).default_width(620.0).vscroll(true).show(ctx, |ui| {
            ui.label("Each rule is a sentence that is true when a shot should be cut. Say what counts and what does not.");
            ui.horizontal(|ui| {
                ui.label("The model is told it is looking at:");
                ui.add(egui::TextEdit::singleline(&mut self.criteria.context).desired_width(f32::INFINITY));
            });
            ui.separator();
            let mut remove = None;
            for (i, rule) in self.criteria.rules.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut rule.enabled, "");
                    ui.add(egui::TextEdit::singleline(&mut rule.name).desired_width(140.0).hint_text("name"));
                    ui.label("cut when probability ≥");
                    ui.add(egui::Slider::new(&mut rule.threshold, 0.05..=0.95).fixed_decimals(2));
                    if ui.small_button("Delete").clicked() {
                        remove = Some(i);
                    }
                });
                ui.add(egui::TextEdit::multiline(&mut rule.statement).desired_rows(3).desired_width(f32::INFINITY));
                ui.add_space(6.0);
            }
            if let Some(i) = remove {
                self.criteria.rules.remove(i);
            }
            if ui.button("Add a rule").clicked() {
                self.criteria.rules.push(Rule {
                    name: format!("rule_{}", self.criteria.rules.len() + 1),
                    enabled: true,
                    threshold: 0.3,
                    statement: String::new(),
                });
            }
            ui.collapsing("Cutting", |ui| {
                let c = &mut self.criteria.cutting;
                ui.checkbox(&mut c.snap_to_shots, "Cut exactly on shot changes when one is close");
                ui.add(egui::Slider::new(&mut c.padding, 0.0..=3.0).text("seconds of padding otherwise"));
                ui.add(egui::Slider::new(&mut c.merge_gap, 0.0..=10.0).text("join flagged seconds closer than this"));
            });
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Save").clicked() {
                    self.notice = match self.criteria.validate().and_then(|_| self.criteria.save(&config::criteria_path())) {
                        Ok(()) => "Criteria saved.".into(),
                        Err(e) => format!("Criteria: {e}"),
                    };
                }
                if ui.button("Reset to defaults").clicked() {
                    self.criteria = Criteria::default();
                }
                ui.label(RichText::new("Lower a threshold to cut more, raise it to cut less.").small().weak());
            });
        });
        self.show_criteria = open;
    }

    fn review_screen(&mut self, ui: &mut egui::Ui, id: u64) {
        let Some(index) = self.jobs.iter().position(|j| j.id == id && j.state == State::NeedsReview) else {
            self.reviewing = None;
            return;
        };
        let mut action = None; // Some(true) = cut, Some(false) = keep everything
        let mut back = false;
        {
            let job = &mut self.jobs[index];
            let report = job.report.as_ref().expect("a job in review has a report");
            ui.horizontal(|ui| {
                if ui.button("< Back").clicked() {
                    back = true;
                }
                ui.heading(job.path.file_name().unwrap_or_default().to_string_lossy());
            });
            ui.label(format!(
                "{} segment(s) flagged, {:.1}s in total. Untick the ones you want to keep.",
                report.segments.len(),
                report.total_flagged_time()
            ));
            ui.separator();
            egui::ScrollArea::vertical().auto_shrink([false, false]).max_height(ui.available_height() - 48.0).show(ui, |ui| {
                for (n, segment) in report.segments.iter().enumerate() {
                    let scores: Vec<String> = segment.max_scores.iter().map(|(k, v)| format!("{k} {v:.2}")).collect();
                    let why = if scores.is_empty() { segment.reasons.join(", ") } else { scores.join(", ") };
                    ui.checkbox(
                        &mut job.selected[n],
                        RichText::new(format!(
                            "{} – {}   ({:.1}s)   {}",
                            &segment.start_time[..10],
                            &segment.end_time[..10],
                            segment.end - segment.start,
                            why
                        ))
                        .strong(),
                    );
                    let step = segment.frames.len().div_ceil(MAX_FRAMES_SHOWN).max(1);
                    egui::ScrollArea::horizontal().id_salt(("frames", n)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            for frame in segment.frames.iter().step_by(step) {
                                ui.vertical(|ui| {
                                    ui.add(
                                        egui::Image::from_uri(format!("file://{}", frame.path.display()))
                                            .fit_to_exact_size(egui::vec2(224.0, 126.0))
                                            .rounding(4.0),
                                    );
                                    ui.label(RichText::new(&hms(frame.time)[..10]).small());
                                });
                            }
                        });
                    });
                    ui.add_space(10.0);
                }
            });
            ui.separator();
            ui.horizontal(|ui| {
                let chosen = job.selected.iter().filter(|s| **s).count();
                let label = match self.settings.mode {
                    CutMode::Remove => format!("Cut {chosen} selected segment(s)"),
                    CutMode::Extract => format!("Save {chosen} selected segment(s) as clips"),
                };
                if ui.add_enabled(chosen > 0, egui::Button::new(RichText::new(label).strong())).clicked() {
                    action = Some(true);
                }
                if ui.button("Keep the video as it is").clicked() {
                    action = Some(false);
                }
            });
        }
        match action {
            Some(true) => {
                self.queue_cut(id);
                self.reviewing = None;
            }
            Some(false) => {
                let job = &mut self.jobs[index];
                job.state = State::Skipped;
                job.message = "Kept as it is".into();
                self.reviewing = None;
            }
            None if back => self.reviewing = None,
            None => {}
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_messages();
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        if !dropped.is_empty() {
            self.add_videos(dropped);
        }

        egui::TopBottomPanel::bottom("bar").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let ready = self.jobs.iter().any(|j| matches!(j.state, State::Queued | State::Failed) && j.stage.is_empty());
                let start = egui::Button::new(RichText::new("  Start  ").strong().size(16.0));
                if ui.add_enabled(ready && self.ffmpeg_error.is_none(), start).clicked() {
                    self.start();
                }
                if self.busy() {
                    ui.label(RichText::new("Working…").color(Color32::LIGHT_BLUE));
                }
                let waiting = self.jobs.iter().filter(|j| j.state == State::NeedsReview).count();
                if waiting > 0 {
                    ui.label(RichText::new(format!("{waiting} video(s) waiting for your review")).color(Color32::YELLOW));
                }
                ui.label(&self.notice);
            });
            ui.add_space(6.0);
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            if let Some(id) = self.reviewing {
                self.review_screen(ui, id);
                return;
            }
            ui.horizontal(|ui| {
                ui.heading(RichText::new("mbc2").size(26.0).strong());
                ui.label(RichText::new("finds the shots you describe and cuts them out").weak());
            });
            if let Some(error) = &self.ffmpeg_error {
                ui.colored_label(Color32::LIGHT_RED, error);
            }
            ui.add_space(8.0);
            self.provider_section(ui);
            ui.add_space(10.0);
            self.videos_section(ui);
            ui.add_space(10.0);
            self.options_section(ui);
        });

        if self.show_criteria {
            self.criteria_window(ctx);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let _ = self.settings.save();
    }
}

/// `mbc2 [--start] [video ...]`: videos on the command line are added to the list.
fn main() -> eframe::Result<()> {
    let mut start = false;
    let mut videos = Vec::new();
    for arg in std::env::args().skip(1) {
        if arg == "--start" {
            start = true;
        } else {
            videos.push(PathBuf::from(arg));
        }
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("mbc2")
            .with_inner_size([900.0, 720.0])
            .with_min_inner_size([680.0, 520.0]),
        ..Default::default()
    };
    eframe::run_native("mbc2", options, Box::new(move |cc| Ok(Box::new(App::new(cc, videos, start)))))
}
