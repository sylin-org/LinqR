use linqr_store::StorageError;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value;
use std::time::Duration;
use ureq::http::{Method, Request};

pub(crate) fn collection_path(name: &str, suffix: &str) -> String {
    const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'~');
    format!(
        "/collections/{}{suffix}",
        utf8_percent_encode(name, SEGMENT)
    )
}

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Read,
    Mutation,
}

#[derive(Clone)]
pub(crate) struct HttpClient {
    base_url: String,
    api_key: Option<String>,
    agent: ureq::Agent,
}

impl HttpClient {
    pub(crate) fn new(
        base_url: impl Into<String>,
        api_key: Option<String>,
        timeout: Duration,
    ) -> Self {
        let base_url = base_url.into().trim_end_matches('/').to_owned();
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .max_redirects(0)
            .http_status_as_error(false)
            .build();
        Self {
            base_url,
            api_key,
            agent: ureq::Agent::new_with_config(config),
        }
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        operation: Operation,
    ) -> Result<(u16, String), StorageError> {
        let mut builder = Request::builder()
            .method(method.clone())
            .uri(format!("{}{path}", self.base_url));
        if let Some(key) = &self.api_key {
            builder = builder.header("api-key", key);
        }
        let payload = if let Some(body) = body {
            builder = builder.header("content-type", "application/json");
            serde_json::to_vec(body).map_err(StorageError::engine)?
        } else {
            Vec::new()
        };
        let request = builder
            .body(payload.as_slice())
            .map_err(StorageError::engine)?;
        let send = || -> Result<_, ureq::Error> {
            let mut response = self.agent.run(request.clone())?;
            Ok((
                response.status().as_u16(),
                response.body_mut().read_to_string()?,
            ))
        };
        let mut retries = 0;
        loop {
            let result = send();
            if matches!(operation, Operation::Read)
                && retries < 2
                && matches!(
                    &result,
                    Ok((429 | 502 | 503 | 504, _))
                        | Err(ureq::Error::Io(_)
                            | ureq::Error::Timeout(_)
                            | ureq::Error::ConnectionFailed
                            | ureq::Error::BodyStalled)
                )
            {
                std::thread::sleep(Duration::from_millis(25 << retries));
                retries += 1;
                continue;
            }
            return result
                .map_err(|e| StorageError::engine(format!("qdrant {method} {path} failed: {e}")));
        }
    }

    fn json(
        method: &str,
        path: &str,
        (status, body): (u16, String),
    ) -> Result<(u16, Value), StorageError> {
        if body.is_empty() {
            return Ok((status, Value::Null));
        }
        let parsed = serde_json::from_str(&body).map_err(|e| {
            StorageError::engine(format!(
                "qdrant {method} {path} returned invalid JSON (status {status}): {e}"
            ))
        })?;
        Ok((status, parsed))
    }

    fn check_status(
        method: &str,
        path: &str,
        status: u16,
        json: Value,
    ) -> Result<Value, StorageError> {
        if (200..300).contains(&status) {
            Ok(json)
        } else {
            // The server may echo the request, including a sealed predicate.
            Err(StorageError::engine(format!(
                "qdrant {method} {path} failed with HTTP {status}"
            )))
        }
    }

    pub(crate) fn get_status(&self, path: &str) -> Result<u16, StorageError> {
        self.request(Method::GET, path, None, Operation::Read)
            .map(|(status, _)| status)
    }

    pub(crate) fn get(&self, path: &str) -> Result<(u16, Value), StorageError> {
        Self::json(
            "GET",
            path,
            self.request(Method::GET, path, None, Operation::Read)?,
        )
    }

    pub(crate) fn put_json(&self, path: &str, body: &Value) -> Result<Value, StorageError> {
        let response = self.request(Method::PUT, path, Some(body), Operation::Mutation)?;
        let (status, json) = Self::json("PUT", path, response)?;
        Self::check_status("PUT", path, status, json)
    }

    pub(super) fn post_json(
        &self,
        operation: Operation,
        path: &str,
        body: &Value,
    ) -> Result<Value, StorageError> {
        let response = self.request(Method::POST, path, Some(body), operation)?;
        let (status, json) = Self::json("POST", path, response)?;
        Self::check_status("POST", path, status, json)
    }

    pub(crate) fn delete(&self, path: &str) -> Result<(u16, Value), StorageError> {
        Self::json(
            "DELETE",
            path,
            self.request(Method::DELETE, path, None, Operation::Mutation)?,
        )
    }
}
