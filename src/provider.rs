//! One request to a decision model: every enabled rule against a few frames.

use crate::config::{Provider, Rule};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    /// The model declined to answer at least one rule.
    Refused,
    /// The provider's safety filter rejected the frames.
    Blocked,
    Error,
}

#[derive(Clone, Debug)]
pub struct Answer {
    pub status: Status,
    pub scores: BTreeMap<String, f64>,
    pub tokens: u64,
    /// US dollars, when the provider reports it or the price is known.
    pub cost: f64,
    pub error: Option<String>,
}

impl Answer {
    fn failed(message: String) -> Answer {
        Answer { status: Status::Error, scores: BTreeMap::new(), tokens: 0, cost: 0.0, error: Some(message) }
    }
}

pub struct Request<'a> {
    pub provider: Provider,
    pub key: &'a str,
    pub model: &'a str,
    pub context: &'a str,
    pub rules: &'a [&'a Rule],
    pub frames: &'a [PathBuf],
    /// Borderline recheck: ask the provider to look at the frames in more detail.
    pub detailed: bool,
}

pub struct VideoRequest<'a> {
    pub key: &'a str,
    pub model: &'a str,
    pub context: &'a str,
    pub rules: &'a [&'a Rule],
    pub video: &'a Path,
}

const GEMINI_SAFETY_CODES: [&str; 5] = ["safety", "prohibited_content", "blocklist", "image_safety", "content_blocked"];
/// Gemini Decision 2 list price per input token (US dollars); the API does not report cost.
const GEMINI_PRICE_PER_TOKEN: f64 = 0.10 / 1_000_000.0;

fn encode(frames: &[PathBuf]) -> Result<Vec<String>, String> {
    frames
        .iter()
        .map(|p| {
            std::fs::read(p)
                .map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes))
                .map_err(|e| format!("{}: {e}", p.display()))
        })
        .collect()
}

fn questions(rules: &[&Rule]) -> Value {
    let map: serde_json::Map<String, Value> = rules
        .iter()
        .map(|r| (r.name.clone(), json!({ "type": "noul", "instructions": r.statement })))
        .collect();
    Value::Object(map)
}

/// (url, headers, body) for one provider.
fn build(req: &Request, images: &[String]) -> (String, Vec<(&'static str, String)>, Value) {
    match req.provider {
        Provider::OpenRouter => {
            let mut state = vec![json!(req.context)];
            state.extend(images.iter().map(|b64| {
                json!({ "type": "image_url", "image_url": { "url": format!("data:image/jpeg;base64,{b64}") } })
            }));
            (
                "https://openrouter.ai/api/v1/decisions".into(),
                vec![("Authorization", format!("Bearer {}", req.key)), ("X-Title", "mbc2".into())],
                json!({ "model": req.model, "state": state, "questions": questions(req.rules) }),
            )
        }
        Provider::TypeSafe => {
            // Images travel in `assets` and are placed in the state by reference string.
            let refs: Vec<String> = (0..images.len()).map(|i| format!("mbc2-frame-{i}")).collect();
            let assets: serde_json::Map<String, Value> = refs
                .iter()
                .zip(images)
                .map(|(r, b64)| (r.clone(), json!({ "type": "image", "format": "jpg", "data_base64": b64 })))
                .collect();
            (
                "https://api.typesafe.ai/v1/systemone".into(),
                vec![
                    ("Authorization", format!("Bearer {}", req.key)),
                    ("TypeSafe-Danger-Zone-Images", "true".into()),
                ],
                json!({
                    "model": req.model,
                    "state": { "context": req.context, "frames": refs },
                    "assets": assets,
                    "questions": questions(req.rules),
                }),
            )
        }
        Provider::Gemini => {
            let resolution = if req.detailed { "high" } else { "low" };
            let mut input = vec![json!({ "type": "text", "text": req.context })];
            input.extend(images.iter().map(|b64| {
                json!({ "type": "image", "data": b64, "mime_type": "image/jpeg", "resolution": resolution })
            }));
            (
                "https://generativelanguage.googleapis.com/v1beta/decisions".into(),
                vec![("x-goog-api-key", req.key.to_string())],
                json!({ "model": req.model, "input": input, "questions": questions(req.rules) }),
            )
        }
    }
}

fn build_gemini_video(req: &VideoRequest, video_b64: &str) -> (String, Vec<(&'static str, String)>, Value) {
    let input = vec![
        json!({ "type": "text", "text": req.context }),
        json!({ "type": "video", "data": video_b64, "mime_type": "video/mp4", "resolution": "low" }),
    ];
    (
        "https://generativelanguage.googleapis.com/v1beta/decisions".into(),
        vec![("x-goog-api-key", req.key.to_string())],
        json!({ "model": req.model, "input": input, "questions": questions(req.rules) }),
    )
}

fn parse(provider: Provider, rules: &[&Rule], data: &Value) -> Answer {
    let mut scores = BTreeMap::new();
    let mut refused = false;
    for rule in rules {
        let ans = &data["answers"][&rule.name];
        match (ans["type"].as_str(), ans["noul"].as_f64()) {
            (Some("noul"), Some(p)) => {
                scores.insert(rule.name.clone(), (p * 10_000.0).round() / 10_000.0);
            }
            _ => refused = true,
        }
    }
    let usage = &data["usage"];
    let tokens = usage["input_tokens"].as_u64().or(usage["total_input_tokens"].as_u64()).unwrap_or(0);
    let cost = match provider {
        Provider::Gemini => tokens as f64 * GEMINI_PRICE_PER_TOKEN,
        _ => usage["cost"].as_f64().unwrap_or(0.0),
    };
    Answer { status: if refused { Status::Refused } else { Status::Ok }, scores, tokens, cost, error: None }
}

fn short(text: &str) -> String {
    text.chars().take(300).collect()
}

fn send(
    provider: Provider,
    rules: &[&Rule],
    url: &str,
    headers: &[(&'static str, String)],
    body: &Value,
    timeout_secs: u64,
) -> Answer {
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(timeout_secs)).build();
    let mut last = String::new();
    for attempt in 0..12u32 {
        let mut call = agent.post(url);
        for (name, value) in headers {
            call = call.set(name, value);
        }
        match call.send_json(body) {
            Ok(resp) => {
                return match resp.into_json::<Value>() {
                    Ok(data) => parse(provider, rules, &data),
                    Err(e) => Answer::failed(format!("unreadable response: {e}")),
                }
            }
            Err(ureq::Error::Status(code, resp)) => {
                let retry_after = resp.header("retry-after").and_then(|v| v.parse::<u64>().ok());
                let text = resp.into_string().unwrap_or_default();
                let err: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                let err_code = match &err["error"]["code"] {
                    Value::String(s) => s.to_lowercase(),
                    other => other.to_string(),
                };
                let message = err["error"]["message"].as_str().map(str::to_string).unwrap_or_else(|| text.clone());
                last = format!("HTTP {code} {err_code}: {}", short(&message));
                if provider == Provider::Gemini && code == 400 && GEMINI_SAFETY_CODES.contains(&err_code.as_str()) {
                    // A finding, not a failure: the filter refused to look at these frames.
                    return Answer {
                        status: Status::Blocked,
                        scores: BTreeMap::new(),
                        tokens: 0,
                        cost: 0.0,
                        error: Some(err_code),
                    };
                }
                if code == 408 || code == 429 || code >= 500 {
                    let wait = retry_after.unwrap_or_else(|| (1u64 << attempt.min(6)).min(60));
                    std::thread::sleep(Duration::from_millis(wait * 1000 + jitter()));
                    continue;
                }
                return Answer::failed(last);
            }
            Err(e) => {
                last = format!("network: {e}");
                std::thread::sleep(Duration::from_millis((1u64 << attempt.min(5)) * 1000 + jitter()));
            }
        }
    }
    Answer::failed(last)
}

/// Sends the request, retrying rate limits and server or network errors.
pub fn ask(req: &Request) -> Answer {
    let images = match encode(req.frames) {
        Ok(images) if !images.is_empty() => images,
        Ok(_) => return Answer::failed("no frames to send".into()),
        Err(e) => return Answer::failed(e),
    };
    let (url, headers, body) = build(req, &images);
    send(req.provider, req.rules, &url, &headers, &body, 120)
}

/// Sends an MP4 video chunk to Gemini Decision 2 at low resolution.
pub fn ask_video(req: &VideoRequest) -> Answer {
    let video_b64 = match std::fs::read(req.video) {
        Ok(bytes) => base64::engine::general_purpose::STANDARD.encode(bytes),
        Err(e) => return Answer::failed(format!("{}: {e}", req.video.display())),
    };
    let (url, headers, body) = build_gemini_video(req, &video_b64);
    send(Provider::Gemini, req.rules, &url, &headers, &body, 180)
}

fn jitter() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_millis() as u64 % 700)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(name: &str) -> Rule {
        Rule { name: name.into(), enabled: true, threshold: 0.3, statement: format!("{name} is shown") }
    }

    fn request<'a>(provider: Provider, rules: &'a [&'a Rule], frames: &'a [PathBuf]) -> Request<'a> {
        Request { provider, key: "KEY", model: "m", context: "ctx", rules, frames, detailed: false }
    }

    #[test]
    fn openrouter_body_carries_images_inline() {
        let r = rule("nudity");
        let rules = [&r];
        let (url, headers, body) = build(&request(Provider::OpenRouter, &rules, &[]), &["QUJD".into()]);
        assert!(url.ends_with("/api/v1/decisions"));
        assert_eq!(headers[0].1, "Bearer KEY");
        assert_eq!(body["state"][0], "ctx");
        assert_eq!(body["state"][1]["image_url"]["url"], "data:image/jpeg;base64,QUJD");
        assert_eq!(body["questions"]["nudity"]["type"], "noul");
    }

    #[test]
    fn typesafe_body_references_every_asset() {
        let r = rule("nudity");
        let rules = [&r];
        let (url, headers, body) = build(&request(Provider::TypeSafe, &rules, &[]), &["QQ==".into(), "Qg==".into()]);
        assert_eq!(url, "https://api.typesafe.ai/v1/systemone");
        assert!(headers.iter().any(|(k, v)| *k == "TypeSafe-Danger-Zone-Images" && v == "true"));
        let frames = body["state"]["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 2);
        for f in frames {
            assert!(body["assets"][f.as_str().unwrap()]["data_base64"].is_string());
        }
    }

    #[test]
    fn gemini_body_uses_resolution() {
        let r = rule("nudity");
        let rules = [&r];
        let mut req = request(Provider::Gemini, &rules, &[]);
        req.detailed = true;
        let (_, headers, body) = build(&req, &["QQ==".into()]);
        assert_eq!(headers[0].0, "x-goog-api-key");
        assert_eq!(body["input"][1]["resolution"], "high");
        assert_eq!(body["questions"]["nudity"]["instructions"], "nudity is shown");
    }

    #[test]
    fn gemini_video_body_encodes_low_res_mp4() {
        let r = rule("nudity");
        let rules = [&r];
        let req = VideoRequest {
            key: "KEY",
            model: "gemini-decision-2",
            context: "Video segment from an animated show:",
            rules: &rules,
            video: Path::new("chunk.mp4"),
        };
        let (url, headers, body) = build_gemini_video(&req, "QUJD");
        assert_eq!(url, "https://generativelanguage.googleapis.com/v1beta/decisions");
        assert_eq!(headers, vec![("x-goog-api-key", "KEY".into())]);
        assert_eq!(body["model"], "gemini-decision-2");
        assert_eq!(body["input"][0]["type"], "text");
        assert_eq!(body["input"][0]["text"], "Video segment from an animated show:");
        assert_eq!(body["input"][1]["type"], "video");
        assert_eq!(body["input"][1]["data"], "QUJD");
        assert_eq!(body["input"][1]["mime_type"], "video/mp4");
        assert_eq!(body["input"][1]["resolution"], "low");
        assert_eq!(body["questions"]["nudity"]["type"], "noul");
    }

    #[test]
    fn parse_reads_scores_and_marks_missing_answers_as_refused() {
        let a = rule("nudity");
        let b = rule("kiss");
        let data = json!({
            "answers": { "nudity": { "type": "noul", "noul": 0.912345 }, "kiss": { "type": "refusal" } },
            "usage": { "input_tokens": 2240, "cost": 0.000047 }
        });
        let ans = parse(Provider::OpenRouter, &[&a, &b], &data);
        assert_eq!(ans.status, Status::Refused);
        assert_eq!(ans.scores["nudity"], 0.9123);
        assert!(!ans.scores.contains_key("kiss"));
        assert_eq!(ans.tokens, 2240);

        let data = json!({ "answers": { "nudity": { "type": "noul", "noul": 0.1 } }, "usage": { "total_input_tokens": 850 } });
        let ans = parse(Provider::Gemini, &[&a], &data);
        assert_eq!(ans.status, Status::Ok);
        assert_eq!(ans.tokens, 850);
        assert!(ans.cost > 0.0);
    }
}
