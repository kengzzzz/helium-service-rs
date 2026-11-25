use std::sync::{Arc, PoisonError, RwLock};

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{
            ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, ETAG,
            IF_NONE_MATCH,
        },
    },
    response::Response,
    routing::get,
};
use bytes::Bytes;
use reqwest::Client;
use serde::Deserialize;
use tokio::time;

use crate::{error::ServiceError, observability, ubo::tags::resource_tag, upstream};

pub(crate) const EMBEDDED_BANGS: &str = include_str!("../assets/bangs.json");
pub(crate) const UPSTREAM_URL: &str =
    "https://raw.githubusercontent.com/imputnet/helium-services/main/svc/bangs/bangs.json";
pub(crate) const BANGS_LIMIT: usize = 16 * 1024 * 1024;
const CACHE_CONTROL_VALUE: &str = "public, max-age=86400, stale-if-error=604800";
const CONTENT_TYPE_VALUE: &str = "application/json; charset=utf-8";

struct Snapshot {
    body: Bytes,
    etag: HeaderValue,
    content_length: HeaderValue,
}

impl Snapshot {
    fn new(body: Bytes) -> Result<Self, String> {
        let text = validate(&body)?;
        let etag = HeaderValue::from_str(&resource_tag(text)).map_err(|err| err.to_string())?;
        let content_length = HeaderValue::from(body.len());
        Ok(Self {
            body,
            etag,
            content_length,
        })
    }
}

#[derive(Clone)]
pub(crate) struct BangsService {
    current: Arc<RwLock<Arc<Snapshot>>>,
    client: Client,
}

impl Default for BangsService {
    fn default() -> Self {
        let snapshot = Snapshot::new(Bytes::from_static(EMBEDDED_BANGS.as_bytes()))
            .expect("embedded bangs.json must be valid");
        Self {
            current: Arc::new(RwLock::new(Arc::new(snapshot))),
            client: upstream::metadata_client()
                .expect("metadata HTTP client configuration must be valid"),
        }
    }
}

impl BangsService {
    pub(crate) fn spawn_refresh(&self) {
        let service = self.clone();
        tokio::spawn(async move {
            loop {
                match service.refresh().await {
                    Ok(true) => observability::refresh("bangs", "updated", serde_json::Value::Null),
                    Ok(false) => {}
                    Err(err) => observability::refresh(
                        "bangs",
                        "failed",
                        serde_json::json!({ "error": err }),
                    ),
                }
                time::sleep(upstream::REFRESH_INTERVAL).await;
            }
        });
    }

    async fn refresh(&self) -> Result<bool, String> {
        let response =
            upstream::checked_response(self.client.get(UPSTREAM_URL).send().await, "bangs")
                .await
                .map_err(|_| "failed to fetch upstream bangs".to_string())?;
        let body = upstream::read_limited(response, BANGS_LIMIT, "bangs")
            .await
            .map_err(|_| "failed to read upstream bangs".to_string())?;
        self.replace(body)
    }

    fn replace(&self, body: Bytes) -> Result<bool, String> {
        if self.snapshot().body == body {
            return Ok(false);
        }
        let snapshot = Arc::new(Snapshot::new(body)?);
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = snapshot;
        Ok(true)
    }

    fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.current.read().unwrap_or_else(PoisonError::into_inner))
    }
}

#[derive(Deserialize)]
struct Bang {
    #[serde(rename = "s")]
    _name: String,
    #[serde(rename = "ts")]
    _triggers: Vec<String>,
    #[serde(rename = "u")]
    _url: String,
}

pub(crate) fn validate(body: &[u8]) -> Result<&str, String> {
    let text = std::str::from_utf8(body).map_err(|_| "bangs.json is not UTF-8".to_string())?;
    let bangs: Vec<Bang> = serde_json::from_slice(&strip_comments_and_trailing_commas(body))
        .map_err(|err| format!("bangs.json is not a bang definition array: {err}"))?;
    if bangs.is_empty() {
        return Err("bangs.json has no bang definitions".to_string());
    }
    Ok(text)
}

fn strip_comments_and_trailing_commas(source: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(source.len());
    let mut index = 0;
    let mut in_string = false;
    while index < source.len() {
        let byte = source[index];
        if in_string {
            output.push(byte);
            if byte == b'\\' {
                if let Some(&escaped) = source.get(index + 1) {
                    output.push(escaped);
                    index += 1;
                }
            } else if byte == b'"' {
                in_string = false;
            }
        } else if source[index..].starts_with(b"//") {
            while index < source.len() && source[index] != b'\n' {
                index += 1;
            }
            continue;
        } else if source[index..].starts_with(b"/*") {
            index += 2;
            while index < source.len() && !source[index..].starts_with(b"*/") {
                index += 1;
            }
            index += 2;
            continue;
        } else {
            if matches!(byte, b']' | b'}')
                && let Some(last) = output.iter().rposition(|b| !b.is_ascii_whitespace())
                && output[last] == b','
            {
                output.remove(last);
            }
            in_string = byte == b'"';
            output.push(byte);
        }
        index += 1;
    }
    output
}

pub(crate) fn app(service: BangsService) -> Router {
    Router::new()
        .route("/bangs.json", get(get_bangs).head(head_bangs))
        .with_state(service)
}

async fn get_bangs(
    State(service): State<BangsService>,
    headers: HeaderMap,
) -> Result<Response, ServiceError> {
    response(&service, &headers, true)
}

async fn head_bangs(
    State(service): State<BangsService>,
    headers: HeaderMap,
) -> Result<Response, ServiceError> {
    response(&service, &headers, false)
}

fn response(
    service: &BangsService,
    request_headers: &HeaderMap,
    include_body: bool,
) -> Result<Response, ServiceError> {
    let snapshot = service.snapshot();
    let etag = snapshot.etag.as_bytes();
    let cached_on_client = request_headers
        .get(IF_NONE_MATCH)
        .map(|value| {
            value
                .as_bytes()
                .split(|byte| *byte == b',')
                .take(8)
                .any(|candidate| candidate.trim_ascii() == etag)
        })
        .unwrap_or(false);

    let body = if include_body && !cached_on_client {
        Body::from(snapshot.body.clone())
    } else {
        Body::empty()
    };
    let mut response = Response::new(body);
    *response.status_mut() = if cached_on_client {
        StatusCode::NOT_MODIFIED
    } else {
        StatusCode::OK
    };

    let headers = response.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static(CACHE_CONTROL_VALUE));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE_VALUE));
    headers.insert(CONTENT_LENGTH, snapshot.content_length.clone());
    headers.insert(ETAG, snapshot.etag.clone());
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));

    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_generated_bangs_format() {
        validate(EMBEDDED_BANGS.as_bytes()).unwrap();
        validate(include_bytes!("../tests/fixtures/bangs-current.json")).unwrap();
        validate(b"// header\n[\n {\"s\": \"A // B\", \"ts\": [\"a\",], \"u\": \"https://a/{q}\",},\n]\n")
            .unwrap();
        assert!(validate(b"<html>rate limited</html>").is_err());
        assert!(validate(b"// header only\n").is_err());
        assert!(validate(b"[{invalid}]").is_err());
        assert!(validate(b"[]").is_err());
        assert!(validate(b"[{\"s\": \"missing url\", \"ts\": []}]").is_err());
        assert!(validate(&[0xff, b'[', b']']).is_err());
    }

    #[test]
    fn replacing_bangs_updates_body_and_etag() {
        let service = BangsService::default();
        let before = service.snapshot();

        assert!(
            !service
                .replace(Bytes::from_static(EMBEDDED_BANGS.as_bytes()))
                .unwrap()
        );
        assert!(service.replace(Bytes::from_static(b"<html>")).is_err());
        assert_eq!(service.snapshot().etag, before.etag);

        let updated = include_bytes!("../tests/fixtures/bangs-updated.json");
        assert!(service.replace(Bytes::from_static(updated)).unwrap());
        let after = service.snapshot();
        assert_eq!(after.body.as_ref(), updated);
        assert_ne!(after.etag, before.etag);
        assert_eq!(after.content_length, HeaderValue::from(updated.len()));
    }
}
