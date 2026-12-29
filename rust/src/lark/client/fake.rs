//! A client whose requests are recorded and answered by the test. Nothing reaches the network.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{Value, json};

use super::{Body, Clock, Config, DeliveryError, FeishuClient, Method, Request};

pub struct Sent {
    pub method: Method,
    pub url: String,
    pub content_type: String,
    pub token: Option<String>,
    pub body: Vec<u8>,
}

impl Sent {
    fn new(request: &Request<'_>) -> Self {
        Self {
            method: request.method,
            url: request.url.clone(),
            content_type: request.content_type.to_owned(),
            token: request.token.map(str::to_owned),
            body: match request.body {
                Body::Empty => Vec::new(),
                Body::Json(value) => value.to_string().into_bytes(),
                Body::Bytes(bytes) => bytes.to_vec(),
            },
        }
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    pub fn is_login(&self) -> bool {
        self.url.ends_with("/auth/v3/tenant_access_token/internal")
    }
}

pub type Log = Arc<Mutex<Vec<Sent>>>;

pub fn config(app_id: &str) -> Config {
    Config::from_value(&json!({
        "app_id": app_id, "app_secret": "test-secret", "chat_id": "oc_test",
    }))
    .unwrap()
}

/// Logins succeed with the tokens `t-1`, `t-2`, … valid for two hours; `answer` handles the rest.
pub fn client_at(
    app_id: &str,
    clock: Clock,
    answer: impl Fn(&Sent) -> Result<Value, DeliveryError> + Send + Sync + 'static,
) -> (FeishuClient, Log) {
    let log = Log::default();
    let record = Arc::clone(&log);
    let transport = move |request: &Request<'_>| {
        let sent = Sent::new(request);
        let mut log = record.lock().unwrap();
        let result = if sent.is_login() {
            let logins = log.iter().filter(|sent| sent.is_login()).count() + 1;
            Ok(json!({"code": 0, "tenant_access_token": format!("t-{logins}"), "expire": 7200}))
        } else {
            answer(&sent)
        };
        log.push(sent);
        result
    };
    let client = FeishuClient::with_transport(config(app_id), Box::new(transport), clock);
    (client, log)
}

pub fn client(
    answer: impl Fn(&Sent) -> Result<Value, DeliveryError> + Send + Sync + 'static,
) -> (FeishuClient, Log) {
    client_at("cli_test", Box::new(Instant::now), answer)
}
