//! A routed response that keeps what a route gives it.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Mutex;

use agent_shim_door::route::{ModelChoice, RoutedResponse};
use bytes::Bytes;
use serde_json::Value;

/// A response that keeps what it is given.
#[derive(Default)]
pub struct Kept {
    head: Mutex<Option<(u16, BTreeMap<String, String>)>>,
    body: Mutex<Vec<u8>>,
    ended: Mutex<Option<&'static str>>,
}

impl RoutedResponse for Kept {
    fn headers_sent(&self) -> bool {
        self.head.lock().unwrap().is_some()
    }
    fn start(&self, status: u16, headers: BTreeMap<String, String>) {
        *self.head.lock().unwrap() = Some((status, headers));
    }
    fn flush(&self) {}
    fn write(&self, chunk: Bytes) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.body.lock().unwrap().extend_from_slice(&chunk);
        Box::pin(async {})
    }
    fn end(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        *self.ended.lock().unwrap() = Some("ended");
        Box::pin(async {})
    }
    fn destroy(&self) {
        *self.ended.lock().unwrap() = Some("destroyed");
    }
    fn note_model_choice(&self, _: ModelChoice) {}
}

impl Kept {
    /// How the route finished with it, once it has.
    pub fn ended(&self) -> Option<&'static str> {
        *self.ended.lock().unwrap()
    }
    pub fn status(&self) -> Option<u16> {
        self.head
            .lock()
            .unwrap()
            .as_ref()
            .map(|(status, _)| *status)
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body.lock().unwrap()).into_owned()
    }

    /// The message of an error answer.
    pub fn message(&self) -> String {
        serde_json::from_str::<Value>(&self.text())
            .ok()
            .and_then(|body| Some(body.get("error")?.get("message")?.as_str()?.to_owned()))
            .unwrap_or_default()
    }
    pub fn header(&self, name: &str) -> Option<String> {
        self.head.lock().unwrap().as_ref()?.1.get(name).cloned()
    }
}
