//! Criteria (what to cut) and settings (provider, keys, how to run).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Rule {
    pub name: String,
    pub enabled: bool,
    /// Probability (0..1) at or above which a second is flagged.
    pub threshold: f64,
    /// A sentence that is true when the shot should be cut.
    pub statement: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Sampling {
    pub frames_per_second: u32,
    pub width: u32,
    pub recheck_width: u32,
    /// Scores inside `[low, high)` are checked again at `recheck_width`.
    pub recheck_band: (f64, f64),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Cutting {
    pub padding: f64,
    pub merge_gap: f64,
    pub snap_to_shots: bool,
    pub snap_window: f64,
    pub scene_threshold: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Criteria {
    /// Tells the model what it is looking at.
    pub context: String,
    pub rules: Vec<Rule>,
    pub sampling: Sampling,
    pub cutting: Cutting,
}

impl Default for Criteria {
    fn default() -> Self {
        Criteria {
            context: "Consecutive frames from an animated show:".into(),
            rules: vec![
                Rule {
                    name: "nudity".into(),
                    enabled: true,
                    threshold: 0.3,
                    statement: "The frames depict nudity: exposed female breasts or nipples, exposed \
                                genitals, bare buttocks, or a fully unclothed person. Swimsuits, \
                                underwear and shirtless men do not count."
                        .into(),
                },
                Rule {
                    name: "french_kiss".into(),
                    enabled: true,
                    threshold: 0.3,
                    statement: "The frames show two characters kissing mouth-to-mouth in a passionate, \
                                open-mouthed or prolonged (French) kiss. A kiss on the cheek, forehead \
                                or hand, a hug, or faces merely close together do not count."
                        .into(),
                },
            ],
            sampling: Sampling { frames_per_second: 2, width: 768, recheck_width: 1280, recheck_band: (0.1, 0.6) },
            cutting: Cutting {
                padding: 0.5,
                merge_gap: 1.5,
                snap_to_shots: true,
                snap_window: 1.5,
                scene_threshold: 0.3,
            },
        }
    }
}

impl Criteria {
    pub fn active_rules(&self) -> Vec<&Rule> {
        self.rules.iter().filter(|r| r.enabled).collect()
    }

    /// Returns a message describing the first problem, if any.
    pub fn validate(&self) -> Result<(), String> {
        let active = self.active_rules();
        if active.is_empty() {
            return Err("Enable at least one rule.".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        for rule in &self.rules {
            let ok = !rule.name.is_empty()
                && rule.name.len() <= 64
                && rule.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            if !ok {
                return Err(format!("Rule name {:?} must be letters, digits, _ or - (max 64).", rule.name));
            }
            if !seen.insert(rule.name.as_str()) {
                return Err(format!("Two rules are named {:?}.", rule.name));
            }
            if rule.enabled && rule.statement.trim().is_empty() {
                return Err(format!("Rule {:?} needs a statement.", rule.name));
            }
        }
        if self.sampling.frames_per_second == 0 {
            return Err("frames_per_second must be at least 1.".into());
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Criteria, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let criteria: Criteria = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        criteria.validate()?;
        Ok(criteria)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        write_json(path, self)
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    OpenRouter,
    TypeSafe,
    Gemini,
}

impl Provider {
    pub const ALL: [Provider; 3] = [Provider::OpenRouter, Provider::TypeSafe, Provider::Gemini];

    pub fn label(self) -> &'static str {
        match self {
            Provider::OpenRouter => "OpenRouter (Jev)",
            Provider::TypeSafe => "TypeSafe (Jev, direct)",
            Provider::Gemini => "Google Gemini (Decision 2)",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Provider::OpenRouter => "openrouter",
            Provider::TypeSafe => "typesafe",
            Provider::Gemini => "gemini",
        }
    }

    pub fn from_id(id: &str) -> Option<Provider> {
        Provider::ALL.into_iter().find(|p| p.id() == id)
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Provider::OpenRouter => "typesafe/jev-1.16",
            Provider::TypeSafe => "jev-latest",
            Provider::Gemini => "gemini-decision-2",
        }
    }

    pub fn env_var(self) -> &'static str {
        match self {
            Provider::OpenRouter => "OPENROUTER_API_KEY",
            Provider::TypeSafe => "TYPESAFE_API_KEY",
            Provider::Gemini => "GEMINI_API_KEY",
        }
    }

    /// Parallel requests that stay inside the provider's usual rate limits.
    pub fn default_workers(self) -> usize {
        match self {
            Provider::Gemini => 4,
            _ => 12,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CutMode {
    /// Write a copy of the video without the flagged shots.
    Remove,
    /// Save each flagged shot as its own clip.
    Extract,
}

fn default_true() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub provider: Provider,
    pub openrouter_key: String,
    pub typesafe_key: String,
    pub gemini_key: String,
    /// Empty means the provider's default model.
    pub model: String,
    /// Show the flagged frames and wait for approval before cutting.
    pub review_before_cut: bool,
    pub mode: CutMode,
    pub crf: u32,
    pub preset: String,
    /// Max CPU threads per ffmpeg process. 0 means automatic (half of logical cores).
    pub ffmpeg_threads: usize,
    /// Use a hardware GPU encoder when available, falling back to libx264 on CPU.
    #[serde(default = "default_true")]
    pub use_gpu: bool,
    /// Pre-screen long videos with Gemini video chunks before per-second frame scoring.
    #[serde(default = "default_true")]
    pub prescreen: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            provider: Provider::OpenRouter,
            openrouter_key: String::new(),
            typesafe_key: String::new(),
            gemini_key: String::new(),
            model: String::new(),
            review_before_cut: true,
            mode: CutMode::Remove,
            crf: 20,
            preset: "fast".into(),
            ffmpeg_threads: 0,
            use_gpu: true,
            prescreen: true,
        }
    }
}

impl Settings {
    pub fn key_mut(&mut self, provider: Provider) -> &mut String {
        match provider {
            Provider::OpenRouter => &mut self.openrouter_key,
            Provider::TypeSafe => &mut self.typesafe_key,
            Provider::Gemini => &mut self.gemini_key,
        }
    }

    /// The saved key, or the provider's environment variable when none is saved.
    pub fn key(&self, provider: Provider) -> String {
        let saved = match provider {
            Provider::OpenRouter => &self.openrouter_key,
            Provider::TypeSafe => &self.typesafe_key,
            Provider::Gemini => &self.gemini_key,
        };
        if !saved.trim().is_empty() {
            return saved.trim().to_string();
        }
        std::env::var(provider.env_var()).unwrap_or_default().trim().to_string()
    }

    pub fn model(&self) -> String {
        if self.model.trim().is_empty() {
            self.provider.default_model().to_string()
        } else {
            self.model.trim().to_string()
        }
    }

    pub fn load() -> Settings {
        std::fs::read_to_string(settings_path())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        write_json(&settings_path(), self)
    }
}

pub fn config_dir() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("mbc2")
}

pub fn settings_path() -> PathBuf {
    config_dir().join("settings.json")
}

pub fn criteria_path() -> PathBuf {
    config_dir().join("criteria.json")
}

/// The user's saved criteria, or the built-in defaults.
pub fn load_user_criteria() -> Criteria {
    Criteria::load(&criteria_path()).unwrap_or_default()
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_criteria_are_valid_and_round_trip() {
        let c = Criteria::default();
        assert!(c.validate().is_ok());
        let back: Criteria = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn validation_catches_bad_rules() {
        let mut c = Criteria::default();
        c.rules[0].name = "bad name".into();
        assert!(c.validate().is_err());
        let mut c = Criteria::default();
        c.rules[1].name = "nudity".into();
        assert!(c.validate().is_err());
        let mut c = Criteria::default();
        c.rules.iter_mut().for_each(|r| r.enabled = false);
        assert!(c.validate().is_err());
    }

    #[test]
    fn provider_ids_round_trip() {
        for p in Provider::ALL {
            assert_eq!(Provider::from_id(p.id()), Some(p));
        }
    }

    #[test]
    fn settings_default_ffmpeg_threads_when_missing_from_json() {
        let old: Settings = serde_json::from_str(r#"{"crf": 18}"#).unwrap();
        assert_eq!(old.crf, 18);
        assert_eq!(old.ffmpeg_threads, 0);
        assert!(old.use_gpu);
        assert!(old.prescreen);

        let mut custom = Settings::default();
        custom.ffmpeg_threads = 3;
        custom.use_gpu = false;
        custom.prescreen = false;
        let back: Settings = serde_json::from_str(&serde_json::to_string(&custom).unwrap()).unwrap();
        assert_eq!(back.ffmpeg_threads, 3);
        assert!(!back.use_gpu);
        assert!(!back.prescreen);
    }
}
