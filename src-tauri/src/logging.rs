use reqwest::{header, RequestBuilder, Response, ResponseBuilderExt, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Level {
    #[default]
    Info,
    Debug,
}

#[derive(Clone, Copy)]
pub enum BodyKind {
    Text,
    Media,
    Account,
}

pub struct Logger {
    dir: PathBuf,
    debug: AtomicBool,
    writer: Mutex<()>,
}

impl Logger {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            debug: AtomicBool::new(false),
            writer: Mutex::new(()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn set_level(&self, level: Level) {
        self.debug
            .store(matches!(level, Level::Debug), Ordering::Relaxed);
    }

    pub fn is_debug(&self) -> bool {
        self.debug.load(Ordering::Relaxed)
    }

    pub fn info(&self, event: &str, details: Value) {
        let _ = self.write("INFO", event, details);
    }

    pub fn debug(&self, event: &str, details: Value) {
        if self.is_debug() {
            let _ = self.write("DEBUG", event, details);
        }
    }

    fn write(&self, level: &str, event: &str, mut details: Value) -> io::Result<()> {
        sanitize(&mut details);
        let time_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let mut line = serde_json::to_vec(&json!({
            "timeMs": time_ms, "level": level, "event": event, "details": details,
        }))?;
        line.push(b'\n');
        let _lock = self
            .writer
            .lock()
            .map_err(|_| io::Error::other("log writer unavailable"))?;
        fs::create_dir_all(&self.dir)?;
        let active = self.dir.join("beatmaps-starter.jsonl");
        if fs::metadata(&active).is_ok_and(|file| file.len() >= 16 * 1024 * 1024) {
            let previous = self.dir.join("beatmaps-starter.previous.jsonl");
            if previous.exists() {
                fs::remove_file(&previous)?;
            }
            fs::rename(&active, previous)?;
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(active)?
            .write_all(&line)
    }

    pub async fn send(&self, builder: RequestBuilder, kind: BodyKind) -> reqwest::Result<Response> {
        let (client, request) = builder.build_split();
        let request = request?;
        let id = uuid::Uuid::new_v4();
        let started = Instant::now();
        let method = request.method().to_string();
        let url = visible_url(request.url(), self.is_debug());
        if self.is_debug() {
            self.debug("http.request", json!({
                "id": id.to_string(), "method": method, "url": url,
                "headers": logged_headers(request.headers()),
                "body": request.body().and_then(|body| body.as_bytes()).map(|bytes| logged_body(bytes, kind)),
            }));
        }
        let response = match client.execute(request).await {
            Ok(response) => response,
            Err(error) => {
                self.info(
                    "http.error",
                    json!({
                        "id": id.to_string(), "method": method, "url": visible_url(&url, false),
                        "elapsedMs": started.elapsed().as_millis(),
                        "timeout": error.is_timeout(), "connect": error.is_connect(),
                    }),
                );
                return Err(error);
            }
        };
        let status = response.status();
        self.info(
            "http.status",
            json!({
                "id": id.to_string(), "method": method, "url": visible_url(&url, false),
                "status": status.as_u16(), "elapsedMs": started.elapsed().as_millis(),
            }),
        );
        if !self.is_debug() {
            return Ok(response);
        }
        let final_url = response.url().clone();
        let headers = logged_headers(response.headers());
        let textual = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|kind| {
                kind.starts_with("text/") || kind.contains("json") || kind.contains("xml")
            });
        if matches!(kind, BodyKind::Text | BodyKind::Account)
            || (!status.is_success()
                && (textual
                    || response
                        .content_length()
                        .is_some_and(|size| size <= 64 * 1024)))
        {
            let mut rebuilt = tauri::http::Response::builder()
                .status(status)
                .version(response.version())
                .url(final_url.clone());
            *rebuilt.headers_mut().expect("response headers") = response.headers().clone();
            let bytes = match response.bytes().await {
                Ok(bytes) => bytes,
                Err(error) => {
                    self.debug(
                        "http.body-error",
                        json!({"id": id.to_string(), "timeout": error.is_timeout()}),
                    );
                    return Err(error);
                }
            };
            self.debug("http.response", json!({
                "id": id.to_string(), "url": visible_url(&final_url, true), "status": status.as_u16(),
                "headers": headers, "body": logged_body(&bytes, kind),
            }));
            return Ok(rebuilt.body(bytes).expect("valid HTTP response").into());
        }
        self.debug("http.response", json!({
            "id": id.to_string(), "url": visible_url(&final_url, true), "status": status.as_u16(),
            "headers": headers, "bodyBytes": response.content_length(),
        }));
        Ok(response)
    }
}

pub fn logged_body(bytes: &[u8], kind: BodyKind) -> Value {
    if let Ok(body) = serde_json::from_slice(bytes) {
        return body;
    }
    if matches!(kind, BodyKind::Account) {
        return json!({ "accountBodyBytes": bytes.len() });
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => json!(text),
        Err(_) => json!({ "binaryBodyBytes": bytes.len() }),
    }
}

fn logged_headers(headers: &header::HeaderMap) -> Value {
    Value::Object(
        headers
            .keys()
            .map(|key| {
                let values: Vec<_> = headers
                    .get_all(key)
                    .iter()
                    .map(|value| value.to_str().unwrap_or("<binary>"))
                    .collect();
                (key.to_string(), json!(values))
            })
            .collect(),
    )
}

fn private_field(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.contains("cookie")
        || key.contains("password")
        || key.contains("token")
        || matches!(
            key.as_str(),
            "authorization"
                | "proxy-authorization"
                | "captcha"
                | "secret"
                | "key"
                | "unikey"
                | "qrcode_key"
                | "qrurl"
                | "sessdata"
                | "bili_jct"
                | "music_u"
                | "sapisid"
                | "csrf"
                | "accesskey"
                | "access_key"
                | "phone"
                | "cellphone"
                | "email"
        )
}

fn visible_url(url: &Url, query: bool) -> Url {
    let mut url = url.clone();
    let _ = url.set_username("");
    let _ = url.set_password(None);
    if !query {
        url.set_query(None);
        url.set_fragment(None);
    } else if url.query_pairs().any(|(key, _)| private_field(&key)) {
        let parameters: Vec<_> = url.query_pairs().into_owned().collect();
        url.query_pairs_mut()
            .clear()
            .extend_pairs(parameters.into_iter().map(|(key, value)| {
                let value = if private_field(&key) {
                    "[redacted]".into()
                } else {
                    value
                };
                (key, value)
            }));
    }
    url
}

fn sanitize(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                if private_field(key) {
                    *value = json!("[redacted]");
                } else {
                    sanitize(value);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(sanitize),
        Value::String(value) if value.starts_with("https://") || value.starts_with("http://") => {
            if let Ok(url) = Url::parse(value) {
                *value = visible_url(&url, true).into();
            }
        }
        _ => {}
    }
}
