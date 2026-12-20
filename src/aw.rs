use std::collections::BTreeMap;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const WATCHER_NAME: &str = "aw-watcher-afk-prompt";
pub const DATA_KEY: &str = "message";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AwEvent {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub timestamp: DateTime<Utc>,
    pub duration: f64,
    pub data: Value,
}

impl AwEvent {
    pub fn end(&self) -> DateTime<Utc> {
        self.timestamp + Duration::milliseconds((self.duration * 1000.0) as i64)
    }

    pub fn status(&self) -> Option<&str> {
        self.data.get("status").and_then(Value::as_str)
    }

    pub fn is_afk(&self) -> bool {
        matches!(self.status(), Some("afk" | "system-afk"))
    }

    pub fn message(&self) -> Option<&str> {
        self.data.get(DATA_KEY).and_then(Value::as_str)
    }
}

#[derive(Debug, Clone)]
pub struct SplitPayload {
    pub start: DateTime<Utc>,
    pub duration_secs: f64,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct BucketIds {
    pub prompt_bucket: String,
    pub afk_bucket: String,
    pub window_bucket: Option<String>,
    pub lid_bucket: Option<String>,
}

pub struct AwClient {
    base_url: String,
    hostname: String,
    agent: ureq::Agent,
}

impl AwClient {
    pub fn new(base_url: &str) -> Self {
        let hostname = gethostname::gethostname().to_string_lossy().into_owned();
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(StdDuration::from_secs(5))
            .timeout_read(StdDuration::from_secs(20))
            .build();
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            hostname,
            agent,
        }
    }

    pub fn prompt_bucket_id(&self) -> String {
        format!("{WATCHER_NAME}_{}", self.hostname)
    }

    pub fn get_buckets(&self) -> Result<BTreeMap<String, Value>, String> {
        let url = format!("{}/api/0/buckets/", self.base_url);
        let resp = self
            .agent
            .get(&url)
            .call()
            .map_err(|e| format!("GET {url}: {e}"))?;
        resp.into_json::<BTreeMap<String, Value>>()
            .map_err(|e| format!("parse buckets json: {e}"))
    }

    pub fn resolve_buckets(&self, enable_lid: bool) -> Result<BucketIds, String> {
        let buckets = self.get_buckets()?;
        let names: Vec<String> = buckets.keys().cloned().collect();
        let afk_bucket = find_afk_bucket(&names)?;
        let window_bucket = find_window_bucket(&names);
        let lid_bucket = if enable_lid {
            find_lid_bucket(&names)?
        } else {
            None
        };
        let prompt_bucket = self.prompt_bucket_id();
        Ok(BucketIds {
            prompt_bucket,
            afk_bucket,
            window_bucket,
            lid_bucket,
        })
    }

    pub fn ensure_prompt_bucket(&self) -> Result<(), String> {
        let bucket_id = self.prompt_bucket_id();
        let buckets = self.get_buckets()?;
        if buckets.contains_key(&bucket_id) {
            return Ok(());
        }
        let url = format!("{}/api/0/buckets/{bucket_id}", self.base_url);
        let body = json!({
            "client": WATCHER_NAME,
            "hostname": self.hostname,
            "type": "afktask",
        });
        self.agent
            .post(&url)
            .send_json(body)
            .map_err(|e| format!("create bucket {bucket_id}: {e}"))?;
        Ok(())
    }

    pub fn get_events(
        &self,
        bucket_id: &str,
        limit: usize,
        start: Option<DateTime<Utc>>,
    ) -> Result<Vec<AwEvent>, String> {
        let url = format!("{}/api/0/buckets/{bucket_id}/events", self.base_url);
        let mut req = self.agent.get(&url).query("limit", &limit.to_string());
        if let Some(s) = start {
            req = req.query("start", &s.to_rfc3339());
        }
        let resp = req.call().map_err(|e| format!("GET {url}: {e}"))?;
        resp.into_json::<Vec<AwEvent>>()
            .map_err(|e| format!("parse events from {bucket_id}: {e}"))
    }

    pub fn insert_event(&self, bucket_id: &str, event: &AwEvent) -> Result<(), String> {
        let url = format!("{}/api/0/buckets/{bucket_id}/events", self.base_url);
        let mut last_err = String::new();
        for attempt in 0..3 {
            match self.agent.post(&url).send_json(json!([event])) {
                Ok(_) => return Ok(()),
                Err(ureq::Error::Status(code, _)) if code < 500 => {
                    return Err(format!("POST {url}: HTTP {code}"));
                }
                Err(e) => {
                    last_err = format!("POST {url}: {e}");
                    if attempt < 2 {
                        std::thread::sleep(StdDuration::from_secs(2));
                    }
                }
            }
        }
        Err(last_err)
    }

    pub fn post_single_event(
        &self,
        bucket_id: &str,
        start: DateTime<Utc>,
        duration_secs: f64,
        message: &str,
    ) -> Result<(), String> {
        let event = AwEvent {
            id: None,
            timestamp: start,
            duration: duration_secs,
            data: json!({ DATA_KEY: message }),
        };
        self.insert_event(bucket_id, &event)
    }

    pub fn post_split_events(
        &self,
        bucket_id: &str,
        original_start: DateTime<Utc>,
        segments: &[SplitPayload],
    ) -> Result<(), String> {
        let split_id = format!("{}", original_start.timestamp());
        let count = segments.len();
        for (i, seg) in segments.iter().enumerate() {
            let event = AwEvent {
                id: None,
                timestamp: seg.start,
                duration: seg.duration_secs,
                data: json!({
                    DATA_KEY: seg.message,
                    "split": true,
                    "split_count": count,
                    "split_index": i,
                    "split_id": split_id,
                }),
            };
            self.insert_event(bucket_id, &event)?;
        }
        Ok(())
    }
}

pub fn find_afk_bucket(buckets: &[String]) -> Result<String, String> {
    let mut matches: Vec<&String> = buckets
        .iter()
        .filter(|b| {
            b.contains("aw-watcher-afk")
                && !b.contains("lid")
                && !b.contains("afk-prompt")
                && !b.contains("ask-away")
                && !b.contains("-synced-from-")
        })
        .collect();
    matches.sort();
    match matches.as_slice() {
        [] => Err("Cannot find local aw-watcher-afk bucket".into()),
        [one] => Ok((*one).clone()),
        many => Err(format!("Found multiple local afk buckets: {many:?}")),
    }
}

pub fn find_window_bucket(buckets: &[String]) -> Option<String> {
    let mut matches: Vec<&String> = buckets
        .iter()
        .filter(|b| b.contains("aw-watcher-window") && !b.contains("-synced-from-"))
        .collect();
    matches.sort();
    matches.first().map(|s| (*s).clone())
}

pub fn find_lid_bucket(buckets: &[String]) -> Result<Option<String>, String> {
    let mut matches: Vec<&String> = buckets
        .iter()
        .filter(|b| b.contains("lid") && !b.contains("-synced-from-"))
        .collect();
    matches.sort();
    match matches.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some((*one).clone())),
        many => Err(format!("Found multiple local lid buckets: {many:?}")),
    }
}
