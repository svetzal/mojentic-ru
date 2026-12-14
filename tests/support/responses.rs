//! Captured Responses API exchanges from `fixtures/openai_responses`, and a scripted
//! in-process server that returns them. Responses that the capture does not have are
//! built here, and their names start with `constructed_`.
use crate::boundary::Fixture;
use async_trait::async_trait;
use mojentic::llm::gateways::OpenAIGateway;
use mojentic::llm::recovery::{RecoveryGateway, RecoveryPolicy};
use mojentic::llm::tools::{FunctionDescriptor, LlmTool, ToolDescriptor, ToolRunCtx};
use mojentic::llm::{LlmMessage, NativeItems};
use mojentic::tracer::{EventStore, LlmCallTracerEvent, LlmResponseTracerEvent, TracerSystem};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::instrument::WithSubscriber;

pub const MODEL: &str = "gpt-6.2-sol";

macro_rules! fixtures {
    ($($name:literal),* $(,)?) => {
        pub fn read(name: &str) -> &'static str {
            match name {
                $($name => include_str!(concat!("../fixtures/openai_responses/", $name)),)*
                _ => panic!("unknown fixture {name}"),
            }
        }
    };
}
fixtures!(
    "error_orphan_tool_output.json",
    "image.json",
    "image.request.json",
    "reasoning_removed.json",
    "stream_text.sse",
    "stream_tool_call.sse",
    "stream_truncated.sse",
    "structured.json",
    "structured.request.json",
    "tool_round_1.json",
    "tool_round_1.request.json",
    "tool_round_2.json",
    "tool_round_2.request.json",
    "tool_round_3.json",
    "tool_round_3.request.json",
    "truncated.json",
);

pub fn response(name: &str) -> Value {
    serde_json::from_str(read(&format!("{name}.json"))).expect("fixture response")
}
pub fn request(name: &str) -> Value {
    serde_json::from_str(read(&format!("{name}.request.json"))).expect("fixture request")
}
/// The `input` of each request in the captured tool conversation.
pub fn captured_inputs() -> Vec<Value> {
    (1..=3)
        .map(|round| request(&format!("tool_round_{round}"))["input"].clone())
        .collect()
}
/// The user message that started the captured tool conversation.
pub fn prompt() -> LlmMessage {
    LlmMessage::user(
        request("tool_round_1")["input"][0]["content"]
            .as_str()
            .expect("captured prompt"),
    )
}
pub fn user(text: &str) -> Value {
    json!({"role": "user", "content": text})
}

// Constructed from OpenAI's documentation. No capture exists.
pub fn constructed_refusal() -> Value {
    let mut refusal = response("structured");
    refusal["output"] = json!([{
        "type": "message", "id": "msg_constructed", "role": "assistant", "status": "completed",
        "content": [{"type": "refusal", "refusal": "I cannot help with that."}],
    }]);
    refusal
}
// Constructed from OpenAI's documentation. No capture exists.
pub fn constructed_failure() -> Value {
    let mut failure = response("truncated");
    failure["status"] = json!("failed");
    failure["incomplete_details"] = Value::Null;
    failure["output"] = json!([]);
    failure["error"] = json!({"code": "server_error", "message": "The model failed to respond."});
    failure
}
// Constructed: the first tool round, stopped by the output limit.
pub fn constructed_incomplete_tool_call() -> Value {
    let mut incomplete = response("tool_round_1");
    incomplete["status"] = json!("incomplete");
    incomplete["incomplete_details"] = json!({"reason": "max_output_tokens"});
    incomplete
}

pub fn event(kind: &str, mut fields: Value) -> String {
    fields["type"] = json!(kind);
    format!("event: {kind}\ndata: {fields}\n\n")
}
pub fn text_delta(text: &str) -> String {
    event("response.output_text.delta", json!({"delta": text}))
}
pub fn arguments_delta(text: &str) -> String {
    event("response.function_call_arguments.delta", json!({"delta": text}))
}
/// The terminal event that carries a response object.
pub fn terminal(response: &Value) -> String {
    let status = response["status"].as_str().expect("status");
    event(&format!("response.{status}"), json!({"response": response}))
}

#[derive(Clone)]
pub enum Reply {
    Body(u16, String),
    /// A body in network chunks of the given size.
    Chunks(String, usize),
    /// A body whose connection fails after the last byte.
    Cut(String),
}
pub fn ok(response: &Value) -> Reply {
    Reply::Body(200, response.to_string())
}
pub fn sse(body: impl Into<String>) -> Reply {
    Reply::Body(200, body.into())
}
pub fn busy() -> Reply {
    Reply::Body(503, r#"{"error":{"code":"server_error","message":"busy"}}"#.into())
}

/// Gives each request the next reply, and fails on a request without one.
pub struct Server(Fixture);
pub fn serve(replies: impl IntoIterator<Item = Reply>) -> Server {
    let replies = Mutex::new(replies.into_iter().collect::<VecDeque<_>>());
    let fixture = Fixture::new();
    fixture.respond(move |request| {
        let reply = replies.lock().expect("replies").pop_front();
        let (status, parts) = match reply {
            Some(Reply::Body(status, body)) => (status, vec![Ok(body.into_bytes())]),
            Some(Reply::Chunks(body, size)) => {
                (200, body.as_bytes().chunks(size).map(|part| Ok(part.to_vec())).collect())
            }
            Some(Reply::Cut(body)) => {
                let failure = std::io::Error::other("connection closed");
                (200, vec![Ok(body.into_bytes()), Err(failure)])
            }
            None => panic!("unexpected request to {}", request.url()),
        };
        http::Response::builder()
            .status(status)
            .body(reqwest::Body::wrap_stream(futures::stream::iter(parts)))
            .expect("scripted response")
            .into()
    });
    Server(fixture)
}
impl Server {
    pub fn url(&self) -> String {
        format!("{}/v1", self.0.url())
    }
    /// The default gateway: only the key and the base URL are set.
    pub fn gateway(&self) -> OpenAIGateway {
        OpenAIGateway::with_api_key_and_base_url("key", self.url())
            .with_transport(self.0.transport())
    }
    pub fn chat_gateway(&self) -> OpenAIGateway {
        crate::boundary::chat_completions_gateway("key", self.url())
            .with_transport(self.0.transport())
    }
    /// The default gateway with two attempts and no delay between them.
    pub fn recovering(&self) -> RecoveryGateway<OpenAIGateway> {
        let policy = RecoveryPolicy {
            max_attempts: std::num::NonZeroU32::new(2).expect("attempts"),
            base_delay: Duration::ZERO,
            ..Default::default()
        };
        self.gateway().with_recovery(policy).expect("policy")
    }
    pub fn paths(&self) -> Vec<String> {
        self.0
            .requests()
            .iter()
            .map(|request| request.url().path().to_string())
            .collect()
    }
    pub fn raw_bodies(&self) -> Vec<String> {
        let body = |request: &reqwest::Request| {
            let bytes = request.body().and_then(reqwest::Body::as_bytes).expect("body").to_vec();
            String::from_utf8(bytes).expect("UTF-8 body")
        };
        self.0.requests().iter().map(body).collect()
    }
    pub fn bodies(&self) -> Vec<Value> {
        self.raw_bodies()
            .iter()
            .map(|body| serde_json::from_str(body).expect("JSON"))
            .collect()
    }
    pub fn inputs(&self) -> Vec<Value> {
        self.bodies().iter().map(|body| body["input"].clone()).collect()
    }
}

/// The tool of the captured conversation. Records the accounts it looked up.
#[derive(Clone, Default)]
pub struct LookupBalance(pub Arc<Mutex<Vec<i64>>>);
impl LookupBalance {
    pub fn tools(&self) -> Vec<Box<dyn LlmTool>> {
        vec![Box::new(self.clone())]
    }
    pub fn accounts(&self) -> Vec<i64> {
        self.0.lock().expect("accounts").clone()
    }
}
#[async_trait]
impl LlmTool for LookupBalance {
    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _: &ToolRunCtx,
    ) -> mojentic::error::Result<Value> {
        let account = args["account"].as_i64().expect("account");
        self.0.lock().expect("accounts").push(account);
        Ok(json!(HashMap::from([(1153, 48_211), (857, 90_017)])[&account]))
    }
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".into(),
            function: FunctionDescriptor {
                name: "lookup_balance".into(),
                description: "Return the balance in cents for an account number".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {"account": {"type": "integer"}, "currency": {"type": "string"}},
                    "required": ["account"],
                }),
            },
        }
    }
    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

pub fn native(items: Value) -> NativeItems {
    NativeItems {
        api: "openai_responses".into(),
        model: MODEL.into(),
        items: items.as_array().expect("items").clone(),
    }
}
pub fn assistant(text: &str, native_items: NativeItems) -> LlmMessage {
    LlmMessage {
        native_items: Some(native_items),
        ..LlmMessage::assistant(text)
    }
}

/// The model calls and responses that a tracer recorded, in order.
#[derive(Default)]
pub struct Traces {
    pub calls: Vec<LlmCallTracerEvent>,
    pub replies: Vec<LlmResponseTracerEvent>,
}
pub fn tracer() -> (Arc<TracerSystem>, Arc<Mutex<Traces>>) {
    let traces = Arc::new(Mutex::new(Traces::default()));
    let recorded = traces.clone();
    let store = EventStore::new(Some(Arc::new(move |event| {
        let Some(event) = event.as_any() else { return };
        let mut traces = recorded.lock().expect("traces");
        traces.calls.extend(event.downcast_ref::<LlmCallTracerEvent>().cloned());
        traces.replies.extend(event.downcast_ref::<LlmResponseTracerEvent>().cloned());
    })));
    (Arc::new(TracerSystem::new(Some(Arc::new(store)), true)), traces)
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log").extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
/// Run `work` and return its output with everything that it logged.
pub async fn with_log<T>(work: impl std::future::Future<Output = T>) -> (T, String) {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let output = work.with_subscriber(subscriber).await;
    let text = String::from_utf8(log.0.lock().expect("log").clone()).expect("UTF-8 log");
    (output, text)
}
