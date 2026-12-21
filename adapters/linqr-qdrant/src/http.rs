use linqr_store::StorageError;
use serde_json::Value;
use std::time::Duration;

#[derive(Clone)]
pub(crate) struct HttpClient {
    base_url: String,
    api_key: Option<String>,
    agent: ureq::Agent,
}

impl HttpClient {
    pub(crate) fn new(base_url: impl Into<String>, api_key: Option<String>) -> Self {
        let base_url = base_url.into().trim_end_matches('/').to_owned();
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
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

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn read_json(
        method: &str,
        path: &str,
        mut resp: ureq::http::Response<ureq::Body>,
    ) -> Result<(u16, Value), StorageError> {
        let status = resp.status().as_u16();
        let body = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| StorageError::engine(format!("qdrant {method} {path} read failed: {e}")))?;
        if body.is_empty() {
            return Ok((status, Value::Null));
        }
        let parsed: Value = serde_json::from_str(&body).map_err(|e| {
            StorageError::engine(format!(
                "qdrant {method} {path} returned invalid JSON (status {status}): {e}"
            ))
        })?;
        Ok((status, parsed))
    }

    fn check_status(method: &str, path: &str, status: u16, json: Value) -> Result<Value, StorageError> {
        if (200..300).contains(&status) {
            Ok(json)
        } else {
            Err(StorageError::engine(format!(
                "qdrant {method} {path} failed with HTTP {status}: {json}"
            )))
        }
    }

    pub(crate) fn get_status(&self, path: &str) -> Result<u16, StorageError> {
        let mut req = self.agent.get(self.url(path));
        if let Some(key) = &self.api_key {
            req = req.header("api-key", key);
        }
        let resp = req
            .call()
            .map_err(|e| StorageError::engine(format!("qdrant GET {path} failed: {e}")))?;
        Ok(resp.status().as_u16())
    }

    pub(crate) fn get(&self, path: &str) -> Result<(u16, Value), StorageError> {
        let mut req = self.agent.get(self.url(path));
        if let Some(key) = &self.api_key {
            req = req.header("api-key", key);
        }
        let resp = req
            .call()
            .map_err(|e| StorageError::engine(format!("qdrant GET {path} failed: {e}")))?;
        Self::read_json("GET", path, resp)
    }

    pub(crate) fn put_json(&self, path: &str, body: &Value) -> Result<Value, StorageError> {
        let payload = serde_json::to_string(body)
            .map_err(|e| StorageError::engine(format!("qdrant JSON encode failed: {e}")))?;
        let mut req = self
            .agent
            .put(self.url(path))
            .header("content-type", "application/json");
        if let Some(key) = &self.api_key {
            req = req.header("api-key", key);
        }
        let resp = req
            .send(payload.as_bytes())
            .map_err(|e| StorageError::engine(format!("qdrant PUT {path} failed: {e}")))?;
        let (status, json) = Self::read_json("PUT", path, resp)?;
        Self::check_status("PUT", path, status, json)
    }

    pub(crate) fn post_json(&self, path: &str, body: &Value) -> Result<Value, StorageError> {
        let payload = serde_json::to_string(body)
            .map_err(|e| StorageError::engine(format!("qdrant JSON encode failed: {e}")))?;
        let mut req = self
            .agent
            .post(self.url(path))
            .header("content-type", "application/json");
        if let Some(key) = &self.api_key {
            req = req.header("api-key", key);
        }
        let resp = req
            .send(payload.as_bytes())
            .map_err(|e| StorageError::engine(format!("qdrant POST {path} failed: {e}")))?;
        let (status, json) = Self::read_json("POST", path, resp)?;
        Self::check_status("POST", path, status, json)
    }

    pub(crate) fn delete(&self, path: &str) -> Result<(u16, Value), StorageError> {
        let mut req = self.agent.delete(self.url(path));
        if let Some(key) = &self.api_key {
            req = req.header("api-key", key);
        }
        let resp = req
            .call()
            .map_err(|e| StorageError::engine(format!("qdrant DELETE {path} failed: {e}")))?;
        Self::read_json("DELETE", path, resp)
    }
}
