use crate::error::{MojenticError, Result};
use crate::llm::gateway::{CompletionConfig, LlmGateway, StreamChunk};
use crate::llm::models::{
    LlmGatewayResponse, LlmMessage, LlmToolCall, MessageRole, NativeItems, ResponseEvidence,
};
use crate::llm::stream_events::{StreamEvent, StreamEventError, StreamEventStream};
use crate::llm::tools::{
    LlmTool, SerialToolRunner, ToolCallExecution, ToolCallOutcome, ToolRunCtx, ToolRunner,
};
use crate::tracer::TracerSystem;
use futures::stream::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use tracing::{info, warn};
use uuid::Uuid;

/// The text of a finished answer, and the messages that led to it: each assistant
/// tool call, each tool result and the answer itself.
pub(crate) struct Turn {
    pub(crate) text: String,
    pub(crate) messages: Vec<LlmMessage>,
}

/// What a streamed turn yields. `Finished` is last, and only after success.
pub(crate) enum TurnEvent {
    Text(String),
    Finished(Vec<LlmMessage>),
}

/// Main interface for LLM interactions
#[derive(Clone)]
pub struct LlmBroker {
    model: String,
    gateway: Arc<dyn LlmGateway>,
    tracer: Option<Arc<TracerSystem>>,
    tool_runner: Arc<dyn ToolRunner>,
}

impl LlmBroker {
    /// Create a new LLM broker
    ///
    /// Uses [`SerialToolRunner`] as the tool execution strategy. Callers that
    /// want parallel fan-out should use [`LlmBroker::with_tool_runner`].
    ///
    /// # Arguments
    ///
    /// * `model` - The name of the LLM model to use
    /// * `gateway` - The gateway to use for LLM communication
    /// * `tracer` - Optional tracer system for observability
    pub fn new(
        model: impl Into<String>,
        gateway: Arc<dyn LlmGateway>,
        tracer: Option<Arc<TracerSystem>>,
    ) -> Self {
        Self {
            model: model.into(),
            gateway,
            tracer,
            tool_runner: Arc::new(SerialToolRunner),
        }
    }

    /// Create a new LLM broker with an explicit tool runner.
    ///
    /// Use this when you want [`crate::llm::tools::ParallelToolRunner`] (or a
    /// custom strategy) instead of the default serial runner.
    pub fn with_tool_runner(
        model: impl Into<String>,
        gateway: Arc<dyn LlmGateway>,
        tracer: Option<Arc<TracerSystem>>,
        tool_runner: Arc<dyn ToolRunner>,
    ) -> Self {
        Self {
            model: model.into(),
            gateway,
            tracer,
            tool_runner,
        }
    }

    /// Return one native provider response without executing tools or extending history.
    /// The caller supplies the complete context for each request.
    ///
    /// # Errors
    /// Returns gateway errors unchanged.
    pub async fn generate_response(
        &self,
        messages: &[LlmMessage],
        tools: Option<&[Box<dyn LlmTool>]>,
        config: Option<CompletionConfig>,
        correlation_id: Option<String>,
    ) -> Result<LlmGatewayResponse> {
        let config = config.unwrap_or_default();
        let correlation_id = correlation_id.unwrap_or_else(|| Uuid::new_v4().to_string());
        self.trace_call(messages, tools, &config, "LlmBroker", &correlation_id);

        // Measure call duration
        let start = std::time::Instant::now();

        // Make initial LLM call
        let response = self.gateway.complete(&self.model, messages, tools, &config).await?;

        let call_duration_ms = start.elapsed().as_secs_f64() * 1000.0;

        self.trace_response(
            response.content.as_deref().unwrap_or_default(),
            &response.tool_calls,
            call_duration_ms,
            response.evidence.clone(),
            "LlmBroker",
            &correlation_id,
        );

        Ok(response)
    }

    /// Generate text response from LLM
    ///
    /// # Arguments
    ///
    /// * `messages` - The messages to send to the LLM
    /// * `tools` - Optional tools available to the LLM
    /// * `config` - Optional completion configuration
    /// * `correlation_id` - Optional correlation ID for tracing (generates UUID if None)
    ///
    /// # Errors
    /// An answer from OpenAI's Responses API that stopped early or is a refusal
    /// returns [`MojenticError::IncompleteCompletion`]. Use
    /// [`Self::generate_response`] to inspect one, or the finish reason of any
    /// other gateway.
    pub async fn generate(
        &self,
        messages: &[LlmMessage],
        tools: Option<&[Box<dyn LlmTool>]>,
        config: Option<CompletionConfig>,
        correlation_id: Option<String>,
    ) -> Result<String> {
        let turn = self.generate_turn(messages, tools, config, correlation_id).await?;
        Ok(turn.text)
    }

    /// Run the tool loop until the model answers, and keep the messages it added.
    pub(crate) async fn generate_turn(
        &self,
        messages: &[LlmMessage],
        tools: Option<&[Box<dyn LlmTool>]>,
        config: Option<CompletionConfig>,
        correlation_id: Option<String>,
    ) -> Result<Turn> {
        let config = config.unwrap_or_default();
        let correlation_id = correlation_id.unwrap_or_else(|| Uuid::new_v4().to_string());
        let mut history = messages.to_vec();
        let mut iteration: usize = 0;

        loop {
            let response = self
                .generate_response(
                    &history,
                    tools,
                    Some(config.clone()),
                    Some(correlation_id.clone()),
                )
                .await?;

            let Some(tools) = tools.filter(|_| !response.tool_calls.is_empty()) else {
                let (text, answer) = final_answer(response)?;
                history.push(answer);
                return Ok(Turn {
                    text,
                    messages: history.split_off(messages.len()),
                });
            };
            if config.tool_iteration_limit_reached(iteration) {
                return Err(MojenticError::MaxToolIterationsExceeded {
                    limit: config.max_tool_iterations,
                });
            }
            iteration = iteration.saturating_add(1);
            info!("Tool calls requested: {}", response.tool_calls.len());

            let results = self
                .run_tools(&response.tool_calls, tools, &correlation_id, "LlmBroker")
                .await?;
            history.push(LlmMessage {
                role: MessageRole::Assistant,
                content: response.content,
                tool_calls: Some(response.tool_calls),
                image_paths: None,
                reasoning_content: response.thinking.filter(|_| config.preserve_reasoning),
                native_items: response.native_items,
            });
            history.extend(results);
        }
    }

    /// Run the requested tools, and make the message that reports each result.
    async fn run_tools(
        &self,
        calls: &[LlmToolCall],
        tools: &[Box<dyn LlmTool>],
        correlation_id: &str,
        source: &'static str,
    ) -> Result<Vec<LlmMessage>> {
        let outcomes = self.run_tool_batch(calls, tools, correlation_id, source).await?;
        calls
            .iter()
            .zip(&outcomes)
            .map(|(call, outcome)| tool_message(call, outcome))
            .collect()
    }

    /// Dispatch a batch of tool calls through the configured [`ToolRunner`]
    /// and record per-call + batch tracer events.
    async fn run_tool_batch(
        &self,
        tool_calls: &[LlmToolCall],
        tools: &[Box<dyn LlmTool>],
        correlation_id: &str,
        source: &'static str,
    ) -> Result<Vec<ToolCallOutcome>> {
        let executions: Vec<ToolCallExecution> = tool_calls
            .iter()
            .enumerate()
            .map(|(idx, tc)| ToolCallExecution {
                id: tc.id.clone().unwrap_or_else(|| format!("call_{idx}")),
                name: tc.name.clone(),
                args: tc.arguments.clone(),
            })
            .collect();

        let ctx = ToolRunCtx {
            correlation_id: Some(correlation_id.to_string()),
            source: Some(source.to_string()),
            ..Default::default()
        };

        let batch_start = std::time::Instant::now();
        let outcomes = self.tool_runner.run_batch(&executions, tools, &ctx).await;
        let batch_duration_ms = batch_start.elapsed().as_secs_f64() * 1000.0;

        if let Some(tracer) = &self.tracer {
            for (exec, outcome) in executions.iter().zip(outcomes.iter()) {
                tracer.record_tool_call(
                    &outcome.name,
                    exec.args.clone(),
                    outcome.result.clone().unwrap_or(serde_json::Value::Null),
                    Some(source.to_string()),
                    Some(outcome.duration_ms as f64),
                    source,
                    correlation_id,
                );
            }
            if outcomes.len() > 1 {
                let ok = outcomes.iter().filter(|o| o.ok).count();
                let fail = outcomes.len() - ok;
                tracer.record_tool_batch(
                    uuid::Uuid::new_v4().to_string(),
                    outcomes.iter().map(|o| o.name.clone()).collect(),
                    ok,
                    fail,
                    batch_duration_ms,
                    Some(source.to_string()),
                    source,
                    correlation_id,
                );
            }
        }

        // Tool execution errors surface inside outcomes; we only short-circuit
        // if no outcomes were produced (which the runner shouldn't do, but
        // belt-and-braces).
        if outcomes.len() != tool_calls.len() {
            return Err(MojenticError::ToolError(format!(
                "tool runner returned {} outcomes for {} calls",
                outcomes.len(),
                tool_calls.len()
            )));
        }

        Ok(outcomes)
    }

    /// Generate structured object response from LLM
    ///
    /// # Arguments
    ///
    /// * `messages` - The messages to send to the LLM
    /// * `config` - Optional completion configuration
    /// * `correlation_id` - Optional correlation ID for tracing (generates UUID if None)
    pub async fn generate_object<T>(
        &self,
        messages: &[LlmMessage],
        config: Option<CompletionConfig>,
        correlation_id: Option<String>,
    ) -> Result<T>
    where
        T: for<'de> Deserialize<'de> + Serialize + schemars::JsonSchema + Send,
    {
        let config = config.unwrap_or_default();
        let correlation_id = correlation_id.unwrap_or_else(|| Uuid::new_v4().to_string());

        // Generate JSON schema for the type
        let schema = serde_json::to_value(schemars::schema_for!(T))?;

        const SOURCE: &str = "LlmBroker::generate_object";
        self.trace_call(messages, None, &config, SOURCE, &correlation_id);

        // Measure call duration
        let start = std::time::Instant::now();

        // Call the gateway with the schema
        let response = self
            .gateway
            .complete_json_response(&self.model, messages, schema, &config)
            .await;

        let call_duration_ms = start.elapsed().as_secs_f64() * 1000.0;
        if let Err(MojenticError::IncompleteCompletion(evidence)) = &response {
            let evidence = evidence.as_ref().clone();
            self.trace_response("", &[], call_duration_ms, evidence, SOURCE, &correlation_id);
        }
        let response = response?;

        let json_response = response.object.ok_or_else(|| {
            MojenticError::GatewayError("Structured response carried no object".to_string())
        })?;

        let object_str = serde_json::to_string_pretty(&json_response).unwrap_or_default();
        self.trace_response(
            &format!("Structured response: {object_str}"),
            &[],
            call_duration_ms,
            response.evidence,
            SOURCE,
            &correlation_id,
        );

        // Deserialize the JSON into the target type
        let object: T = serde_json::from_value(json_response)?;

        Ok(object)
    }

    /// Generate streaming text response from LLM
    ///
    /// Returns a stream that yields content chunks as they arrive. When tool calls
    /// are detected, the broker executes them and streams the LLM's follow-up
    /// response.
    ///
    /// # Arguments
    ///
    /// * `messages` - The messages to send to the LLM
    /// * `tools` - Optional tools available to the LLM
    /// * `config` - Optional completion configuration
    /// * `correlation_id` - Optional correlation ID for tracing (generates UUID if None)
    ///
    /// # Example
    ///
    /// ```ignore
    /// use futures::stream::StreamExt;
    ///
    /// let broker = LlmBroker::new("qwen3:32b", gateway, None);
    /// let messages = vec![LlmMessage::user("Tell me a story")];
    ///
    /// let mut stream = broker.generate_stream(&messages, None, None, None);
    /// while let Some(result) = stream.next().await {
    ///     match result {
    ///         Ok(chunk) => print!("{}", chunk),
    ///         Err(e) => eprintln!("Error: {}", e),
    ///     }
    /// }
    /// ```
    pub fn generate_stream<'a>(
        &'a self,
        messages: &'a [LlmMessage],
        tools: Option<&'a [Box<dyn LlmTool>]>,
        config: Option<CompletionConfig>,
        correlation_id: Option<String>,
    ) -> Pin<Box<dyn Stream<Item = Result<String>> + 'a>> {
        let turn = self.stream_turn(messages, tools, config, correlation_id);
        Box::pin(turn.filter_map(|event| {
            futures::future::ready(match event {
                Ok(TurnEvent::Text(text)) => Some(Ok(text)),
                Ok(TurnEvent::Finished(_)) => None,
                Err(error) => Some(Err(error)),
            })
        }))
    }

    /// The streaming form of [`Self::generate_turn`].
    pub(crate) fn stream_turn<'a>(
        &'a self,
        messages: &'a [LlmMessage],
        tools: Option<&'a [Box<dyn LlmTool>]>,
        config: Option<CompletionConfig>,
        correlation_id: Option<String>,
    ) -> impl Stream<Item = Result<TurnEvent>> + 'a {
        const SOURCE: &str = "LlmBroker::generate_stream";
        let config = config.unwrap_or_default();
        let correlation_id = correlation_id.unwrap_or_else(|| Uuid::new_v4().to_string());
        async_stream::try_stream! {
            let mut history = messages.to_vec();
            let mut iteration: usize = 0;
            loop {
                if config.tool_iteration_limit_reached(iteration) {
                    Err(MojenticError::MaxToolIterationsExceeded {
                        limit: config.max_tool_iterations,
                    })?;
                }
                iteration = iteration.saturating_add(1);
                self.trace_call(&history, tools, &config, SOURCE, &correlation_id);

                let mut evidence = ResponseEvidence::default();
                let mut content = String::new();
                let mut reasoning = String::new();
                let mut tool_calls = Vec::new();
                let mut native_items = None;
                let mut failure = None;

                let start = std::time::Instant::now();
                let mut stream =
                    self.gateway.complete_stream(&self.model, &history, tools, &config);
                while let Some(chunk) = stream.next().await {
                    match chunk {
                        Ok(StreamChunk::Content(text)) => {
                            content.push_str(&text);
                            yield TurnEvent::Text(text);
                        }
                        Ok(StreamChunk::ToolCalls(calls)) => tool_calls = calls,
                        Ok(StreamChunk::Thinking(thinking)) => {
                            if config.preserve_reasoning {
                                reasoning.push_str(&thinking);
                            }
                        }
                        Ok(StreamChunk::Progress(_)) => {}
                        Ok(StreamChunk::Completed { evidence: reported, native_items: items }) => {
                            add_evidence(&mut evidence, reported);
                            native_items = Some(items);
                        }
                        Ok(StreamChunk::Metrics(metrics)) => {
                            crate::llm::stream_timing::retain_timing(&mut evidence, &metrics);
                            evidence
                                .metadata
                                .insert("stream_metrics".into(), serde_json::json!(metrics));
                            evidence.usage = metrics.provider_usage.or(evidence.usage.take());
                        }
                        Err(error) => {
                            if let MojenticError::IncompleteCompletion(reported) = &error {
                                add_evidence(&mut evidence, reported.as_ref().clone());
                            }
                            failure = Some(error);
                            break;
                        }
                    }
                }
                drop(stream);

                let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
                self.trace_response(
                    &content,
                    &tool_calls,
                    duration_ms,
                    evidence,
                    SOURCE,
                    &correlation_id,
                );
                // Publish terminal timing before propagating the original error.
                // Failed output must never reach tool execution or session history.
                if let Some(error) = failure {
                    Err(error)?;
                }

                let Some(tools) = tools.filter(|_| !tool_calls.is_empty()) else {
                    if !tool_calls.is_empty() {
                        warn!("LLM requested tool calls but no tools provided");
                        native_items = None;
                    }
                    history.push(answer_message(&content, native_items));
                    yield TurnEvent::Finished(history.split_off(messages.len()));
                    return;
                };
                info!("Processing {} tool call(s) in stream", tool_calls.len());
                let results = self.run_tools(&tool_calls, tools, &correlation_id, SOURCE).await?;
                history.push(LlmMessage {
                    role: MessageRole::Assistant,
                    content: Some(content),
                    tool_calls: Some(tool_calls),
                    image_paths: None,
                    reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
                    native_items,
                });
                history.extend(results);
            }
        }
    }

    /// Stream one turn as [`StreamEvent`]s, ending with terminal completion evidence.
    ///
    /// The stream yields [`StreamEvent::Content`] in order, then exactly one
    /// terminal event: [`StreamEvent::Completed`] when the provider finished
    /// with `stop` and sent its terminal marker, or [`StreamEvent::Error`]
    /// otherwise. Nothing follows the terminal event. Content that arrived
    /// before an error is evidence, not a complete result.
    ///
    /// This sends one request with no tools. Tool iterations are forced to
    /// zero, and there is no retry, continuation or recursion. Dropping the
    /// stream (or breaking out of the loop that reads it) cancels the request.
    ///
    /// The tracer records the call when the request starts and the response,
    /// with its evidence, when the terminal event arrives. A consumer that
    /// stops early gets a traced call and no traced response. A gateway that
    /// does not support this API yields a single
    /// [`StreamEventError::StreamEventsUnsupported`] error, sends no request,
    /// and records nothing.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use futures::StreamExt;
    /// use mojentic::llm::gateways::OllamaGateway;
    /// use mojentic::llm::{LlmBroker, LlmMessage, StreamEvent};
    /// use std::sync::Arc;
    ///
    /// # async fn run() {
    /// let broker = LlmBroker::new("qwen3:32b", Arc::new(OllamaGateway::new()), None);
    /// let messages = vec![LlmMessage::user("Write a haiku about rivers.")];
    ///
    /// let mut events = broker.generate_stream_events(&messages, None, None);
    /// while let Some(event) = events.next().await {
    ///     match event {
    ///         StreamEvent::Content(text) => print!("{text}"),
    ///         StreamEvent::Completed(evidence) => println!("\nusage: {:?}", evidence.usage),
    ///         StreamEvent::Error(error) => eprintln!("\nincomplete: {error}"),
    ///         _ => {}
    ///     }
    /// }
    /// # }
    /// ```
    pub fn generate_stream_events<'a>(
        &'a self,
        messages: &'a [LlmMessage],
        config: Option<CompletionConfig>,
        correlation_id: Option<String>,
    ) -> StreamEventStream<'a> {
        const SOURCE: &str = "LlmBroker::generate_stream_events";
        let config = CompletionConfig {
            max_tool_iterations: 0,
            ..config.unwrap_or_default()
        };
        let correlation_id = correlation_id.unwrap_or_else(|| Uuid::new_v4().to_string());

        Box::pin(async_stream::stream! {
            let mut events =
                match self.gateway.complete_stream_events(&self.model, messages, &config) {
                    Ok(events) => events,
                    Err(error) => {
                        yield StreamEvent::Error(error);
                        return;
                    }
                };

            self.trace_call(messages, None, &config, SOURCE, &correlation_id);
            let start = std::time::Instant::now();

            let mut content = String::new();
            let terminal = loop {
                match events.next().await {
                    Some(StreamEvent::Content(text)) => {
                        content.push_str(&text);
                        yield StreamEvent::Content(text);
                    }
                    Some(StreamEvent::Metrics(metrics)) => yield StreamEvent::Metrics(metrics),
                    Some(terminal) => break terminal,
                    None => break StreamEvent::Error(StreamEventError::IncompleteStream(None)),
                }
            };

            self.trace_response(
                &content,
                &[],
                start.elapsed().as_secs_f64() * 1000.0,
                terminal_evidence(&terminal),
                SOURCE,
                &correlation_id,
            );
            yield terminal;
        })
    }

    fn trace_call(
        &self,
        messages: &[LlmMessage],
        tools: Option<&[Box<dyn LlmTool>]>,
        config: &CompletionConfig,
        source: &str,
        correlation_id: &str,
    ) {
        let Some(tracer) = &self.tracer else { return };
        let describe = |tool: &dyn LlmTool| {
            let function = tool.descriptor().function;
            HashMap::from([
                ("name".to_string(), serde_json::json!(function.name)),
                ("description".to_string(), serde_json::json!(function.description)),
            ])
        };
        tracer.record_llm_call_with_metadata(
            &self.model,
            messages_for_trace(messages),
            config.temperature.map(f64::from),
            tools.map(|tools| tools.iter().map(|tool| describe(tool.as_ref())).collect()),
            self.api_metadata().collect(),
            source,
            correlation_id,
        );
    }

    fn trace_response(
        &self,
        content: &str,
        tool_calls: &[LlmToolCall],
        duration_ms: f64,
        mut evidence: ResponseEvidence,
        source: &str,
        correlation_id: &str,
    ) {
        let Some(tracer) = &self.tracer else { return };
        let describe = |call: &LlmToolCall| {
            let id = call.id.iter().map(|id| ("id".to_string(), serde_json::json!(id)));
            std::iter::once(("name".to_string(), serde_json::json!(call.name)))
                .chain(id)
                .collect()
        };
        evidence.metadata.extend(self.api_metadata());
        tracer.record_llm_response_with_evidence(
            &self.model,
            content,
            (!tool_calls.is_empty()).then(|| tool_calls.iter().map(describe).collect()),
            Some(duration_ms),
            evidence,
            source,
            correlation_id,
        );
    }

    /// The OpenAI API in use, for both trace events of a call.
    fn api_metadata(&self) -> impl Iterator<Item = (String, serde_json::Value)> + use<> {
        let api = self.gateway.openai_api();
        api.into_iter().map(|api| ("api".to_string(), api.name().into()))
    }
}

/// The text of a response that ends the turn, and the message that records it.
///
/// Calls that no tool can answer are left out with the native items that hold
/// them, because the provider rejects a call without a result.
fn final_answer(response: LlmGatewayResponse) -> Result<(String, LlmMessage)> {
    let finished = response.evidence.finish_reason.as_deref() == Some("stop");
    let unanswered = !response.tool_calls.is_empty();
    if response.native_items.is_some() && !finished && !unanswered {
        return Err(MojenticError::IncompleteCompletion(Box::new(response.evidence)));
    }
    let text = response.content.unwrap_or_default();
    let answer = answer_message(&text, response.native_items.filter(|_| !unanswered));
    Ok((text, answer))
}

fn answer_message(text: &str, native_items: Option<NativeItems>) -> LlmMessage {
    LlmMessage {
        native_items,
        ..LlmMessage::assistant(text)
    }
}

/// The message that reports a tool's result, or its error, to the model.
fn tool_message(call: &LlmToolCall, outcome: &ToolCallOutcome) -> Result<LlmMessage> {
    let content = if outcome.ok {
        serde_json::to_string(outcome.result.as_ref().unwrap_or(&serde_json::Value::Null))?
    } else {
        serde_json::json!({"error": outcome.error.clone().unwrap_or_default()}).to_string()
    };
    Ok(LlmMessage {
        role: MessageRole::Tool,
        content: Some(content),
        tool_calls: Some(vec![call.clone()]),
        image_paths: None,
        reasoning_content: None,
        native_items: None,
    })
}

/// Add what the provider reported to the client timing that is already there.
fn add_evidence(evidence: &mut ResponseEvidence, reported: ResponseEvidence) {
    evidence.metadata.extend(reported.metadata);
    evidence.usage = reported.usage.or(evidence.usage.take());
    evidence.provider_model = reported.provider_model;
    evidence.finish_reason = reported.finish_reason;
}

/// The simplified message list recorded on an LLM call trace.
fn messages_for_trace(messages: &[LlmMessage]) -> Vec<HashMap<String, serde_json::Value>> {
    messages
        .iter()
        .map(|m| {
            let mut map = HashMap::new();
            map.insert("role".to_string(), serde_json::json!(format!("{:?}", m.role)));
            if let Some(content) = &m.content {
                map.insert("content".to_string(), serde_json::json!(content));
            }
            map
        })
        .collect()
}

/// The provider evidence a terminal stream event carries, for the response trace.
fn terminal_evidence(terminal: &StreamEvent) -> ResponseEvidence {
    match terminal {
        StreamEvent::Completed(evidence) => evidence.clone(),
        StreamEvent::Error(StreamEventError::IncompleteCompletion(evidence))
        | StreamEvent::Error(StreamEventError::IncompleteStream(Some(evidence))) => {
            evidence.as_ref().clone()
        }
        _ => ResponseEvidence::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::models::LlmToolCall;
    use crate::llm::tools::{FunctionDescriptor, ToolDescriptor};
    use async_trait::async_trait;
    use serde::{Deserialize, Serialize};
    use serde_json::Value;
    use std::collections::HashMap;

    #[tokio::test]
    async fn native_response_leaves_tool_dispatch_to_caller() {
        let response = LlmGatewayResponse {
            content: None,
            object: None,
            thinking: None,
            tool_calls: vec![LlmToolCall {
                id: Some("call-1".into()),
                name: "unknown".into(),
                arguments: HashMap::new(),
            }],
            ..Default::default()
        };
        let broker =
            LlmBroker::new("test".to_string(), Arc::new(MockGateway::new(vec![response])), None);
        let messages = vec![LlmMessage::user("hello")];
        let actual = broker
            .generate_response(&messages, Some(&[]), None, None)
            .await
            .expect("native response");
        assert_eq!(actual.tool_calls[0].id.as_deref(), Some("call-1"));
        assert_eq!(messages.len(), 1);
    }

    #[tokio::test]
    async fn unlimited_execution_can_continue_past_default_rounds() {
        let response = LlmGatewayResponse {
            content: None,
            object: None,
            thinking: None,
            tool_calls: vec![LlmToolCall {
                id: Some("call".into()),
                name: "unknown".into(),
                arguments: HashMap::new(),
            }],
            ..Default::default()
        };
        let mut responses = vec![response; 12];
        responses.push(LlmGatewayResponse {
            content: Some("done".into()),
            object: None,
            thinking: None,
            tool_calls: vec![],
            ..Default::default()
        });
        let broker =
            LlmBroker::new("test".to_string(), Arc::new(MockGateway::new(responses)), None);
        let actual = broker
            .generate(
                &[LlmMessage::user("hello")],
                Some(&[]),
                Some(CompletionConfig::default().with_unlimited_tool_iterations()),
                None,
            )
            .await
            .expect("unlimited completion");
        assert_eq!(actual, "done");
    }

    fn reported_evidence() -> crate::llm::models::ResponseEvidence {
        crate::llm::models::ResponseEvidence {
            usage: Some(serde_json::json!({"prompt_tokens": 9, "completion_tokens": 4})),
            provider_model: Some("provider-model-2026".to_string()),
            finish_reason: Some("stop".to_string()),
            metadata: HashMap::from([("id".to_string(), serde_json::json!("resp-1"))]),
        }
    }

    /// A gateway whose ordinary and structured responses carry fixed evidence.
    struct EvidenceGateway {
        evidence: crate::llm::models::ResponseEvidence,
    }

    #[async_trait::async_trait]
    impl LlmGateway for EvidenceGateway {
        async fn complete(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _tools: Option<&[Box<dyn LlmTool>]>,
            _config: &CompletionConfig,
        ) -> Result<LlmGatewayResponse> {
            Ok(LlmGatewayResponse {
                content: Some("answer".to_string()),
                evidence: self.evidence.clone(),
                ..Default::default()
            })
        }

        async fn complete_json(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _schema: Value,
            _config: &CompletionConfig,
        ) -> Result<Value> {
            unreachable!("the broker asks for the structured response with evidence")
        }

        async fn complete_json_response(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _schema: Value,
            _config: &CompletionConfig,
        ) -> Result<LlmGatewayResponse<Value>> {
            Ok(LlmGatewayResponse {
                object: Some(serde_json::json!({"test": "value"})),
                evidence: self.evidence.clone(),
                ..Default::default()
            })
        }

        async fn get_available_models(&self) -> Result<Vec<String>> {
            Ok(vec![])
        }

        async fn calculate_embeddings(
            &self,
            _text: &str,
            _model: Option<&str>,
        ) -> Result<Vec<f32>> {
            Ok(vec![])
        }

        fn complete_stream<'a>(
            &'a self,
            _model: &'a str,
            _messages: &'a [LlmMessage],
            _tools: Option<&'a [Box<dyn LlmTool>]>,
            _config: &'a CompletionConfig,
        ) -> Pin<Box<dyn Stream<Item = Result<StreamChunk>> + Send + 'a>> {
            Box::pin(futures::stream::empty())
        }
    }

    #[tokio::test]
    async fn generate_response_traces_reported_evidence_unchanged() {
        use crate::tracer::testing::{capturing_tracer, responses};

        let (tracer, captured) = capturing_tracer();
        let gateway = Arc::new(EvidenceGateway {
            evidence: reported_evidence(),
        });
        let broker = LlmBroker::new("configured-model", gateway, Some(tracer));

        let response = broker
            .generate_response(&[LlmMessage::user("q")], None, None, None)
            .await
            .unwrap();

        assert_eq!(response.evidence, reported_evidence());
        assert!(matches!(
            captured.lock().unwrap().first(),
            Some(crate::tracer::testing::CapturedLlmEvent::Call(call))
                if call.model == "configured-model"
        ));
        let events = responses(&captured);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].model, "configured-model");
        assert_eq!(events[0].evidence, reported_evidence());
    }

    #[tokio::test]
    async fn generate_response_traces_unknown_usage_as_none() {
        use crate::tracer::testing::{capturing_tracer, responses};

        let (tracer, captured) = capturing_tracer();
        let gateway = Arc::new(EvidenceGateway {
            evidence: Default::default(),
        });
        let broker = LlmBroker::new("configured-model", gateway, Some(tracer));

        broker.generate(&[LlmMessage::user("q")], None, None, None).await.unwrap();

        let events = responses(&captured);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].evidence.usage, None);
        assert_eq!(events[0].evidence.provider_model, None);
    }

    #[tokio::test]
    async fn generate_object_traces_reported_evidence_unchanged() {
        use crate::tracer::testing::{capturing_tracer, responses};

        #[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
        struct TestObject {
            test: String,
        }

        let (tracer, captured) = capturing_tracer();
        let gateway = Arc::new(EvidenceGateway {
            evidence: reported_evidence(),
        });
        let broker = LlmBroker::new("configured-model", gateway, Some(tracer));

        let object: TestObject =
            broker.generate_object(&[LlmMessage::user("q")], None, None).await.unwrap();

        assert_eq!(object.test, "value");
        let events = responses(&captured);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].evidence, reported_evidence());
    }

    mod stream_events {
        use super::*;
        use crate::llm::models::ResponseEvidence;
        use crate::llm::stream_events::{StreamEvent, StreamEventError, StreamEventStream};
        use crate::tracer::testing::{CapturedLlmEvent, capturing_tracer, responses};

        /// Scripted event factory: a fresh copy of the script on every call.
        type Script = fn() -> Vec<StreamEvent>;

        /// A gateway that streams a fixed script of events and remembers the config it saw.
        struct ScriptedEventsGateway {
            script: Script,
            seen_tool_limit: std::sync::Mutex<Option<usize>>,
        }

        impl ScriptedEventsGateway {
            fn new(script: Script) -> Self {
                Self {
                    script,
                    seen_tool_limit: std::sync::Mutex::new(None),
                }
            }
        }

        #[async_trait::async_trait]
        impl LlmGateway for ScriptedEventsGateway {
            async fn complete(
                &self,
                _model: &str,
                _messages: &[LlmMessage],
                _tools: Option<&[Box<dyn LlmTool>]>,
                _config: &CompletionConfig,
            ) -> Result<LlmGatewayResponse> {
                unreachable!("the events API makes no ordinary completion")
            }

            async fn complete_json(
                &self,
                _model: &str,
                _messages: &[LlmMessage],
                _schema: Value,
                _config: &CompletionConfig,
            ) -> Result<Value> {
                unreachable!("the events API makes no structured completion")
            }

            async fn get_available_models(&self) -> Result<Vec<String>> {
                Ok(vec![])
            }

            async fn calculate_embeddings(
                &self,
                _text: &str,
                _model: Option<&str>,
            ) -> Result<Vec<f32>> {
                Ok(vec![])
            }

            fn complete_stream<'a>(
                &'a self,
                _model: &'a str,
                _messages: &'a [LlmMessage],
                _tools: Option<&'a [Box<dyn LlmTool>]>,
                _config: &'a CompletionConfig,
            ) -> Pin<Box<dyn Stream<Item = Result<StreamChunk>> + Send + 'a>> {
                unreachable!("the events API does not use the legacy stream")
            }

            fn complete_stream_events<'a>(
                &'a self,
                _model: &'a str,
                _messages: &'a [LlmMessage],
                config: &'a CompletionConfig,
            ) -> std::result::Result<StreamEventStream<'a>, StreamEventError> {
                *self.seen_tool_limit.lock().unwrap() = Some(config.max_tool_iterations);
                Ok(Box::pin(futures::stream::iter((self.script)())))
            }
        }

        fn stop_evidence() -> ResponseEvidence {
            ResponseEvidence {
                usage: Some(serde_json::json!({"total_tokens": 7})),
                provider_model: Some("provider-model".to_string()),
                finish_reason: Some("stop".to_string()),
                metadata: HashMap::from([("total_duration".to_string(), serde_json::json!(900))]),
            }
        }

        fn broker_with(
            script: Script,
        ) -> (LlmBroker, Arc<ScriptedEventsGateway>, crate::tracer::testing::CapturedLlmEvents)
        {
            let gateway = Arc::new(ScriptedEventsGateway::new(script));
            let (tracer, captured) = capturing_tracer();
            let broker = LlmBroker::new("configured-model", gateway.clone(), Some(tracer));
            (broker, gateway, captured)
        }

        #[tokio::test]
        async fn content_then_completed_is_forwarded_and_traced_with_evidence() {
            let (broker, _, captured) = broker_with(|| {
                vec![
                    StreamEvent::Content("Hel".into()),
                    StreamEvent::Content("lo".into()),
                    StreamEvent::Completed(stop_evidence()),
                ]
            });
            let messages = vec![LlmMessage::user("Hi")];

            let events: Vec<StreamEvent> =
                broker.generate_stream_events(&messages, None, None).collect().await;

            assert!(matches!(
                events.as_slice(),
                [StreamEvent::Content(a), StreamEvent::Content(b), StreamEvent::Completed(evidence)]
                    if a == "Hel" && b == "lo" && *evidence == stop_evidence()
            ));
            let recorded = captured.lock().unwrap().clone();
            assert!(matches!(
                recorded.as_slice(),
                [CapturedLlmEvent::Call(call), CapturedLlmEvent::Response(response)]
                    if call.model == "configured-model"
                        && call.tools.is_none()
                        && response.content == "Hello"
                        && response.model == "configured-model"
                        && response.evidence == stop_evidence()
            ));
        }

        #[tokio::test]
        async fn incomplete_completion_is_traced_with_its_evidence() {
            let (broker, _, captured) = broker_with(|| {
                vec![
                    StreamEvent::Content("Part".into()),
                    StreamEvent::Error(StreamEventError::IncompleteCompletion(Box::new(
                        ResponseEvidence {
                            finish_reason: Some("length".into()),
                            usage: Some(serde_json::json!({"completion_tokens": 16})),
                            ..Default::default()
                        },
                    ))),
                ]
            });
            let messages = vec![LlmMessage::user("Hi")];

            let events: Vec<StreamEvent> =
                broker.generate_stream_events(&messages, None, None).collect().await;

            assert!(matches!(
                events.last(),
                Some(StreamEvent::Error(StreamEventError::IncompleteCompletion(_)))
            ));
            let traced = responses(&captured);
            assert_eq!(traced.len(), 1);
            assert_eq!(traced[0].content, "Part");
            assert_eq!(traced[0].evidence.finish_reason.as_deref(), Some("length"));
            assert_eq!(
                traced[0].evidence.usage,
                Some(serde_json::json!({"completion_tokens": 16}))
            );
        }

        #[tokio::test]
        async fn incomplete_stream_is_traced_with_its_partial_evidence() {
            let (broker, _, captured) = broker_with(|| {
                vec![StreamEvent::Error(StreamEventError::IncompleteStream(
                    Some(Box::new(ResponseEvidence {
                        provider_model: Some("provider-model".into()),
                        ..Default::default()
                    })),
                ))]
            });
            let messages = vec![LlmMessage::user("Hi")];

            let _: Vec<StreamEvent> =
                broker.generate_stream_events(&messages, None, None).collect().await;

            let traced = responses(&captured);
            assert_eq!(traced[0].evidence.provider_model.as_deref(), Some("provider-model"));
        }

        #[tokio::test]
        async fn a_gateway_stream_without_terminal_event_ends_incomplete() {
            let (broker, _, captured) = broker_with(|| vec![StreamEvent::Content("Hi".into())]);
            let messages = vec![LlmMessage::user("Hi")];

            let events: Vec<StreamEvent> =
                broker.generate_stream_events(&messages, None, None).collect().await;

            assert!(matches!(
                events.as_slice(),
                [
                    StreamEvent::Content(_),
                    StreamEvent::Error(StreamEventError::IncompleteStream(None))
                ]
            ));
            assert_eq!(responses(&captured).len(), 1);
        }

        #[tokio::test]
        async fn nothing_follows_the_terminal_event() {
            let (broker, _, _) = broker_with(|| {
                vec![
                    StreamEvent::Completed(stop_evidence()),
                    StreamEvent::Content("late".into()),
                    StreamEvent::Completed(stop_evidence()),
                ]
            });
            let messages = vec![LlmMessage::user("Hi")];

            let events: Vec<StreamEvent> =
                broker.generate_stream_events(&messages, None, None).collect().await;

            assert!(matches!(events.as_slice(), [StreamEvent::Completed(_)]));
        }

        #[tokio::test]
        async fn tool_iterations_are_forced_to_zero() {
            let (broker, gateway, _) =
                broker_with(|| vec![StreamEvent::Completed(stop_evidence())]);
            let messages = vec![LlmMessage::user("Hi")];
            let config = CompletionConfig::default().with_unlimited_tool_iterations();

            let _: Vec<StreamEvent> =
                broker.generate_stream_events(&messages, Some(config), None).collect().await;

            assert_eq!(*gateway.seen_tool_limit.lock().unwrap(), Some(0));
        }

        #[tokio::test]
        async fn stopping_early_traces_the_call_but_no_response() {
            let (broker, _, captured) = broker_with(|| {
                vec![
                    StreamEvent::Content("Hi".into()),
                    StreamEvent::Completed(stop_evidence()),
                ]
            });
            let messages = vec![LlmMessage::user("Hi")];

            let mut stream = broker.generate_stream_events(&messages, None, None);
            assert!(matches!(stream.next().await, Some(StreamEvent::Content(_))));
            drop(stream);

            let recorded = captured.lock().unwrap().clone();
            assert!(matches!(recorded.as_slice(), [CapturedLlmEvent::Call(_)]));
        }

        #[tokio::test]
        async fn an_unsupported_gateway_yields_one_error_without_a_trace() {
            let (tracer, captured) = capturing_tracer();
            let broker = LlmBroker::new(
                "configured-model",
                Arc::new(MockGateway::new(vec![])),
                Some(tracer),
            );
            let messages = vec![LlmMessage::user("Hi")];

            let events: Vec<StreamEvent> =
                broker.generate_stream_events(&messages, None, None).collect().await;

            assert!(matches!(
                events.as_slice(),
                [StreamEvent::Error(
                    StreamEventError::StreamEventsUnsupported
                )]
            ));
            assert!(captured.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn dropping_the_broker_stream_cancels_the_provider_request() {
            use crate::llm::gateways::OllamaGateway;
            use crate::llm::stream_events::testing::endless_stream_fixture;

            let (fixture, closed) =
                endless_stream_fixture("{\"message\":{\"content\":\"Hi\"},\"done\":false}\n").await;
            let url = fixture.url();
            let broker = LlmBroker::new(
                "qwen3:32b",
                Arc::new(OllamaGateway::with_host(url).with_transport(fixture.transport())),
                None,
            );
            let messages = vec![LlmMessage::user("Hi")];

            let mut stream = broker.generate_stream_events(&messages, None, None);
            assert!(matches!(stream.next().await, Some(StreamEvent::Content(_))));
            drop(stream);

            closed.await.expect("response body released on drop");
        }

        #[test]
        fn the_event_stream_can_move_across_threads() {
            fn assert_send<T: Send>(_: &T) {}
            let broker = LlmBroker::new("m", Arc::new(MockGateway::new(vec![])), None);
            let messages = vec![LlmMessage::user("Hi")];

            assert_send(&broker.generate_stream_events(&messages, None, None));
        }
    }

    // Mock gateway for testing
    struct MockGateway {
        responses: Vec<LlmGatewayResponse>,
        call_count: std::sync::Mutex<usize>,
    }

    impl MockGateway {
        fn new(responses: Vec<LlmGatewayResponse>) -> Self {
            Self {
                responses,
                call_count: std::sync::Mutex::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl LlmGateway for MockGateway {
        async fn complete(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _tools: Option<&[Box<dyn LlmTool>]>,
            _config: &CompletionConfig,
        ) -> Result<LlmGatewayResponse> {
            let mut count = self.call_count.lock().unwrap();
            let idx = *count;
            *count += 1;

            if idx < self.responses.len() {
                Ok(self.responses[idx].clone())
            } else {
                Ok(LlmGatewayResponse {
                    content: Some("default response".to_string()),
                    object: None,
                    tool_calls: vec![],
                    thinking: None,
                    ..Default::default()
                })
            }
        }

        async fn complete_json(
            &self,
            _model: &str,
            _messages: &[LlmMessage],
            _schema: Value,
            _config: &CompletionConfig,
        ) -> Result<Value> {
            Ok(serde_json::json!({"test": "value"}))
        }

        async fn get_available_models(&self) -> Result<Vec<String>> {
            Ok(vec!["test-model".to_string()])
        }

        async fn calculate_embeddings(
            &self,
            _text: &str,
            _model: Option<&str>,
        ) -> Result<Vec<f32>> {
            Ok(vec![0.1, 0.2, 0.3])
        }

        fn complete_stream<'a>(
            &'a self,
            _model: &'a str,
            _messages: &'a [LlmMessage],
            _tools: Option<&'a [Box<dyn LlmTool>]>,
            _config: &'a CompletionConfig,
        ) -> Pin<Box<dyn Stream<Item = Result<StreamChunk>> + Send + 'a>> {
            use futures::stream;
            Box::pin(stream::iter(vec![Ok(StreamChunk::Content("test".to_string()))]))
        }
    }

    // Mock tool for testing
    struct MockTool {
        name: String,
        result: Value,
    }

    #[async_trait]

    impl LlmTool for MockTool {
        async fn run(
            &self,
            _args: &HashMap<String, Value>,
            _ctx: &crate::llm::tools::ToolRunCtx,
        ) -> Result<Value> {
            Ok(self.result.clone())
        }

        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                r#type: "function".to_string(),
                function: FunctionDescriptor {
                    name: self.name.clone(),
                    description: "A mock tool".to_string(),
                    parameters: serde_json::json!({}),
                },
            }
        }

        fn clone_box(&self) -> Box<dyn LlmTool> {
            Box::new(MockTool {
                name: self.name.clone(),
                result: self.result.clone(),
            })
        }
    }

    #[tokio::test]
    async fn test_broker_new() {
        let gateway = Arc::new(MockGateway::new(vec![]));
        let broker = LlmBroker::new("test-model", gateway, None);
        assert_eq!(broker.model, "test-model");
        assert_eq!(CompletionConfig::default().max_tool_iterations, 10);
    }

    #[tokio::test]
    async fn test_broker_with_max_tool_iterations() {
        assert_eq!(
            CompletionConfig {
                max_tool_iterations: 3,
                ..Default::default()
            }
            .max_tool_iterations,
            3
        );
    }

    #[tokio::test]
    async fn test_generate_max_tool_iterations_exceeded() {
        // Every response requests a tool call — should hit the limit
        let tool_call = LlmToolCall {
            id: Some("call_loop".to_string()),
            name: "loop_tool".to_string(),
            arguments: HashMap::new(),
        };

        // Supply more responses than the limit so the gateway never runs dry
        let responses: Vec<LlmGatewayResponse> = (0..15)
            .map(|_| LlmGatewayResponse {
                content: None,
                object: None,
                tool_calls: vec![tool_call.clone()],
                thinking: None,
                ..Default::default()
            })
            .collect();

        let gateway = Arc::new(MockGateway::new(responses));
        let broker = LlmBroker::new("test-model", gateway, None);

        let tool = MockTool {
            name: "loop_tool".to_string(),
            result: serde_json::json!({"result": "loop"}),
        };
        let tools: Vec<Box<dyn LlmTool>> = vec![Box::new(tool)];

        let messages = vec![LlmMessage::user("Loop forever")];
        let result = broker
            .generate(
                &messages,
                Some(&tools),
                Some(CompletionConfig {
                    max_tool_iterations: 3,
                    ..Default::default()
                }),
                None,
            )
            .await;

        assert!(result.is_err());
        match result.unwrap_err() {
            crate::error::MojenticError::MaxToolIterationsExceeded { limit } => {
                assert_eq!(limit, 3);
            }
            e => panic!("Expected MaxToolIterationsExceeded, got: {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_generate_stream_max_tool_iterations_exceeded() {
        use futures::stream;

        struct InfiniteToolGateway;

        #[async_trait::async_trait]
        impl LlmGateway for InfiniteToolGateway {
            async fn complete(
                &self,
                _model: &str,
                _messages: &[LlmMessage],
                _tools: Option<&[Box<dyn LlmTool>]>,
                _config: &CompletionConfig,
            ) -> Result<LlmGatewayResponse> {
                Ok(LlmGatewayResponse {
                    content: None,
                    object: None,
                    tool_calls: vec![],
                    thinking: None,
                    ..Default::default()
                })
            }

            async fn complete_json(
                &self,
                _model: &str,
                _messages: &[LlmMessage],
                _schema: serde_json::Value,
                _config: &CompletionConfig,
            ) -> Result<serde_json::Value> {
                Ok(serde_json::json!({}))
            }

            async fn get_available_models(&self) -> Result<Vec<String>> {
                Ok(vec![])
            }

            async fn calculate_embeddings(
                &self,
                _text: &str,
                _model: Option<&str>,
            ) -> Result<Vec<f32>> {
                Ok(vec![])
            }

            fn complete_stream<'a>(
                &'a self,
                _model: &'a str,
                _messages: &'a [LlmMessage],
                _tools: Option<&'a [Box<dyn LlmTool>]>,
                _config: &'a CompletionConfig,
            ) -> std::pin::Pin<
                Box<dyn futures::stream::Stream<Item = Result<StreamChunk>> + Send + 'a>,
            > {
                Box::pin(stream::iter(vec![Ok(StreamChunk::ToolCalls(vec![LlmToolCall {
                    id: Some("call_loop".to_string()),
                    name: "loop_tool".to_string(),
                    arguments: HashMap::new(),
                }]))]))
            }
        }

        let gateway = Arc::new(InfiniteToolGateway);
        let broker = LlmBroker::new("test-model", gateway, None);

        let tool = MockTool {
            name: "loop_tool".to_string(),
            result: serde_json::json!({"result": "loop"}),
        };
        let tools: Vec<Box<dyn LlmTool>> = vec![Box::new(tool)];

        let messages = vec![LlmMessage::user("Loop forever")];
        let mut stream = broker.generate_stream(
            &messages,
            Some(&tools),
            Some(CompletionConfig {
                max_tool_iterations: 2,
                ..Default::default()
            }),
            None,
        );

        let mut found_error = false;
        while let Some(result) = stream.next().await {
            if let Err(crate::error::MojenticError::MaxToolIterationsExceeded { .. }) = result {
                found_error = true;
                break;
            }
        }
        assert!(found_error, "Expected MaxToolIterationsExceeded error in stream");
    }

    #[tokio::test]
    async fn test_broker_new_string_conversion() {
        let gateway = Arc::new(MockGateway::new(vec![]));
        let broker = LlmBroker::new(String::from("my-model"), gateway, None);
        assert_eq!(broker.model, "my-model");
    }

    #[tokio::test]
    async fn test_generate_simple_response() {
        let response = LlmGatewayResponse {
            content: Some("Hello, World!".to_string()),
            object: None,
            tool_calls: vec![],
            thinking: None,
            ..Default::default()
        };

        let gateway = Arc::new(MockGateway::new(vec![response]));
        let broker = LlmBroker::new("test-model", gateway, None);

        let messages = vec![LlmMessage::user("Hi")];
        let result = broker.generate(&messages, None, None, None).await.unwrap();

        assert_eq!(result, "Hello, World!");
    }

    #[tokio::test]
    async fn test_generate_with_custom_config() {
        let response = LlmGatewayResponse {
            content: Some("Response".to_string()),
            object: None,
            tool_calls: vec![],
            thinking: None,
            ..Default::default()
        };

        let gateway = Arc::new(MockGateway::new(vec![response]));
        let broker = LlmBroker::new("test-model", gateway, None);

        let config = CompletionConfig {
            temperature: Some(0.5),
            num_ctx: Some(2048),
            max_tokens: Some(100),
            top_p: None,
            top_k: None,
            response_format: None,
            reasoning_effort: None,
            reasoning_profile: None,
            preserve_reasoning: false,
            max_tool_iterations: 10,
        };

        let messages = vec![LlmMessage::user("Hi")];
        let result = broker.generate(&messages, None, Some(config), None).await.unwrap();

        assert_eq!(result, "Response");
    }

    #[tokio::test]
    async fn test_generate_empty_response_content() {
        let response = LlmGatewayResponse {
            content: None,
            object: None,
            tool_calls: vec![],
            thinking: None,
            ..Default::default()
        };

        let gateway = Arc::new(MockGateway::new(vec![response]));
        let broker = LlmBroker::new("test-model", gateway, None);

        let messages = vec![LlmMessage::user("Hi")];
        let result = broker.generate(&messages, None, None, None).await.unwrap();

        assert_eq!(result, "");
    }

    #[tokio::test]
    async fn test_generate_with_tool_call() {
        let tool_call = LlmToolCall {
            id: Some("call_1".to_string()),
            name: "test_tool".to_string(),
            arguments: HashMap::new(),
        };

        let first_response = LlmGatewayResponse {
            content: None,
            object: None,
            tool_calls: vec![tool_call],
            thinking: None,
            ..Default::default()
        };

        let second_response = LlmGatewayResponse {
            content: Some("After tool execution".to_string()),
            object: None,
            tool_calls: vec![],
            thinking: None,
            ..Default::default()
        };

        let gateway = Arc::new(MockGateway::new(vec![first_response, second_response]));
        let broker = LlmBroker::new("test-model", gateway, None);

        let tool = MockTool {
            name: "test_tool".to_string(),
            result: serde_json::json!({"result": "success"}),
        };

        let tools: Vec<Box<dyn LlmTool>> = vec![Box::new(tool)];

        let messages = vec![LlmMessage::user("Use the tool")];
        let result = broker.generate(&messages, Some(&tools), None, None).await.unwrap();

        assert_eq!(result, "After tool execution");
    }

    #[tokio::test]
    async fn test_generate_with_tool_call_no_tools_provided() {
        let tool_call = LlmToolCall {
            id: Some("call_1".to_string()),
            name: "test_tool".to_string(),
            arguments: HashMap::new(),
        };

        let response = LlmGatewayResponse {
            content: Some("fallback".to_string()),
            object: None,
            tool_calls: vec![tool_call],
            thinking: None,
            ..Default::default()
        };

        let gateway = Arc::new(MockGateway::new(vec![response]));
        let broker = LlmBroker::new("test-model", gateway, None);

        let messages = vec![LlmMessage::user("Use the tool")];
        let result = broker.generate(&messages, None, None, None).await.unwrap();

        assert_eq!(result, "fallback");
    }

    #[tokio::test]
    async fn test_generate_object() {
        #[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
        struct TestObject {
            test: String,
        }

        let gateway = Arc::new(MockGateway::new(vec![]));
        let broker = LlmBroker::new("test-model", gateway, None);

        let messages = vec![LlmMessage::user("Generate object")];
        let result: TestObject = broker.generate_object(&messages, None, None).await.unwrap();

        assert_eq!(result.test, "value");
    }

    #[tokio::test]
    async fn test_generate_object_with_config() {
        #[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
        struct TestData {
            test: String,
        }

        let gateway = Arc::new(MockGateway::new(vec![]));
        let broker = LlmBroker::new("test-model", gateway, None);

        let config = CompletionConfig {
            temperature: Some(0.1),
            num_ctx: Some(1024),
            max_tokens: Some(50),
            top_p: None,
            top_k: None,
            response_format: None,
            reasoning_effort: None,
            reasoning_profile: None,
            preserve_reasoning: false,
            max_tool_iterations: 10,
        };

        let messages = vec![LlmMessage::user("Generate")];
        let result: TestData = broker.generate_object(&messages, Some(config), None).await.unwrap();

        assert_eq!(result.test, "value");
    }

    #[tokio::test]
    async fn test_multiple_messages() {
        let response = LlmGatewayResponse {
            content: Some("Response to conversation".to_string()),
            object: None,
            tool_calls: vec![],
            thinking: None,
            ..Default::default()
        };

        let gateway = Arc::new(MockGateway::new(vec![response]));
        let broker = LlmBroker::new("test-model", gateway, None);

        let messages = vec![
            LlmMessage::system("You are helpful"),
            LlmMessage::user("First message"),
            LlmMessage::assistant("First response"),
            LlmMessage::user("Second message"),
        ];

        let result = broker.generate(&messages, None, None, None).await.unwrap();
        assert_eq!(result, "Response to conversation");
    }

    #[tokio::test]
    async fn test_generate_stream_basic() {
        use futures::stream;

        // Mock gateway that returns a simple stream
        struct StreamingMockGateway;

        #[async_trait::async_trait]
        impl LlmGateway for StreamingMockGateway {
            async fn complete(
                &self,
                _model: &str,
                _messages: &[LlmMessage],
                _tools: Option<&[Box<dyn LlmTool>]>,
                _config: &CompletionConfig,
            ) -> Result<LlmGatewayResponse> {
                Ok(LlmGatewayResponse {
                    content: Some("test".to_string()),
                    object: None,
                    tool_calls: vec![],
                    thinking: None,
                    ..Default::default()
                })
            }

            async fn complete_json(
                &self,
                _model: &str,
                _messages: &[LlmMessage],
                _schema: Value,
                _config: &CompletionConfig,
            ) -> Result<Value> {
                Ok(serde_json::json!({}))
            }

            async fn get_available_models(&self) -> Result<Vec<String>> {
                Ok(vec![])
            }

            async fn calculate_embeddings(
                &self,
                _text: &str,
                _model: Option<&str>,
            ) -> Result<Vec<f32>> {
                Ok(vec![])
            }

            fn complete_stream<'a>(
                &'a self,
                _model: &'a str,
                _messages: &'a [LlmMessage],
                _tools: Option<&'a [Box<dyn LlmTool>]>,
                _config: &'a CompletionConfig,
            ) -> Pin<Box<dyn Stream<Item = Result<StreamChunk>> + Send + 'a>> {
                Box::pin(stream::iter(vec![
                    Ok(StreamChunk::Content("Hello".to_string())),
                    Ok(StreamChunk::Content(" ".to_string())),
                    Ok(StreamChunk::Content("World".to_string())),
                ]))
            }
        }

        let gateway = Arc::new(StreamingMockGateway);
        let broker = LlmBroker::new("test-model", gateway, None);
        let messages = vec![LlmMessage::user("Hello")];

        let mut stream = broker.generate_stream(&messages, None, None, None);
        let mut result = String::new();

        while let Some(chunk) = stream.next().await {
            result.push_str(&chunk.unwrap());
        }

        assert_eq!(result, "Hello World");
    }

    #[tokio::test]
    async fn test_generate_stream_with_tool_calls() {
        use futures::stream;

        // Mock gateway that returns tool calls
        struct ToolCallMockGateway {
            call_count: std::sync::Mutex<usize>,
        }

        impl ToolCallMockGateway {
            fn new() -> Self {
                Self {
                    call_count: std::sync::Mutex::new(0),
                }
            }
        }

        #[async_trait::async_trait]
        impl LlmGateway for ToolCallMockGateway {
            async fn complete(
                &self,
                _model: &str,
                _messages: &[LlmMessage],
                _tools: Option<&[Box<dyn LlmTool>]>,
                _config: &CompletionConfig,
            ) -> Result<LlmGatewayResponse> {
                Ok(LlmGatewayResponse {
                    content: Some("test".to_string()),
                    object: None,
                    tool_calls: vec![],
                    thinking: None,
                    ..Default::default()
                })
            }

            async fn complete_json(
                &self,
                _model: &str,
                _messages: &[LlmMessage],
                _schema: Value,
                _config: &CompletionConfig,
            ) -> Result<Value> {
                Ok(serde_json::json!({}))
            }

            async fn get_available_models(&self) -> Result<Vec<String>> {
                Ok(vec![])
            }

            async fn calculate_embeddings(
                &self,
                _text: &str,
                _model: Option<&str>,
            ) -> Result<Vec<f32>> {
                Ok(vec![])
            }

            fn complete_stream<'a>(
                &'a self,
                _model: &'a str,
                _messages: &'a [LlmMessage],
                _tools: Option<&'a [Box<dyn LlmTool>]>,
                _config: &'a CompletionConfig,
            ) -> Pin<Box<dyn Stream<Item = Result<StreamChunk>> + Send + 'a>> {
                let mut count = self.call_count.lock().unwrap();
                let call_num = *count;
                *count += 1;

                if call_num == 0 {
                    // First call: return content with tool call
                    Box::pin(stream::iter(vec![
                        Ok(StreamChunk::Content("Initial ".to_string())),
                        Ok(StreamChunk::Content("response".to_string())),
                        Ok(StreamChunk::ToolCalls(vec![LlmToolCall {
                            id: Some("call_1".to_string()),
                            name: "test_tool".to_string(),
                            arguments: HashMap::new(),
                        }])),
                    ]))
                } else {
                    // Second call (after tool execution): return final content
                    Box::pin(stream::iter(vec![
                        Ok(StreamChunk::Content("After ".to_string())),
                        Ok(StreamChunk::Content("tool".to_string())),
                    ]))
                }
            }
        }

        let gateway = Arc::new(ToolCallMockGateway::new());
        let broker = LlmBroker::new("test-model", gateway, None);

        let tool = MockTool {
            name: "test_tool".to_string(),
            result: serde_json::json!({"result": "success"}),
        };
        let tools: Vec<Box<dyn LlmTool>> = vec![Box::new(tool)];

        let messages = vec![LlmMessage::user("Use the tool")];
        let mut stream = broker.generate_stream(&messages, Some(&tools), None, None);

        let mut result = String::new();
        while let Some(chunk) = stream.next().await {
            result.push_str(&chunk.unwrap());
        }

        // Should contain both initial response and post-tool response
        assert!(result.contains("Initial response"));
        assert!(result.contains("After tool"));
    }

    #[tokio::test]
    async fn test_generate_stream_without_tools() {
        use futures::stream;

        struct SimpleStreamGateway;

        #[async_trait::async_trait]
        impl LlmGateway for SimpleStreamGateway {
            async fn complete(
                &self,
                _model: &str,
                _messages: &[LlmMessage],
                _tools: Option<&[Box<dyn LlmTool>]>,
                _config: &CompletionConfig,
            ) -> Result<LlmGatewayResponse> {
                Ok(LlmGatewayResponse {
                    content: Some("test".to_string()),
                    object: None,
                    tool_calls: vec![],
                    thinking: None,
                    ..Default::default()
                })
            }

            async fn complete_json(
                &self,
                _model: &str,
                _messages: &[LlmMessage],
                _schema: Value,
                _config: &CompletionConfig,
            ) -> Result<Value> {
                Ok(serde_json::json!({}))
            }

            async fn get_available_models(&self) -> Result<Vec<String>> {
                Ok(vec![])
            }

            async fn calculate_embeddings(
                &self,
                _text: &str,
                _model: Option<&str>,
            ) -> Result<Vec<f32>> {
                Ok(vec![])
            }

            fn complete_stream<'a>(
                &'a self,
                _model: &'a str,
                _messages: &'a [LlmMessage],
                _tools: Option<&'a [Box<dyn LlmTool>]>,
                _config: &'a CompletionConfig,
            ) -> Pin<Box<dyn Stream<Item = Result<StreamChunk>> + Send + 'a>> {
                // Simple stream with no tool calls
                Box::pin(stream::iter(vec![
                    Ok(StreamChunk::Content("Simple ".to_string())),
                    Ok(StreamChunk::Content("stream".to_string())),
                ]))
            }
        }

        let gateway = Arc::new(SimpleStreamGateway);
        let broker = LlmBroker::new("test-model", gateway, None);

        let messages = vec![LlmMessage::user("Test")];
        let mut stream = broker.generate_stream(&messages, None, None, None);

        let mut result = String::new();
        while let Some(chunk) = stream.next().await {
            result.push_str(&chunk.unwrap());
        }

        assert_eq!(result, "Simple stream");
    }

    #[tokio::test]
    async fn test_tracer_integration() {
        use crate::tracer::TracerSystem;

        let response = LlmGatewayResponse {
            content: Some("Test response".to_string()),
            object: None,
            tool_calls: vec![],
            thinking: None,
            ..Default::default()
        };

        let gateway = Arc::new(MockGateway::new(vec![response]));
        let tracer = Arc::new(TracerSystem::default());
        let broker = LlmBroker::new("test-model", gateway, Some(tracer.clone()));

        let messages = vec![LlmMessage::user("Test")];
        let correlation_id = "test-correlation-123";

        let result = broker
            .generate(&messages, None, None, Some(correlation_id.to_string()))
            .await
            .unwrap();

        assert_eq!(result, "Test response");

        // Verify tracer recorded events
        assert_eq!(tracer.len(), 2); // One LLM call + one LLM response

        // Verify correlation ID is preserved
        let summaries = tracer.get_event_summaries(None, None, None);
        assert!(summaries[0].contains(correlation_id));
        assert!(summaries[1].contains(correlation_id));
    }

    #[tokio::test]
    async fn test_tracer_with_tool_calls() {
        use crate::tracer::TracerSystem;

        let tool_call = LlmToolCall {
            id: Some("call_1".to_string()),
            name: "test_tool".to_string(),
            arguments: HashMap::new(),
        };

        let first_response = LlmGatewayResponse {
            content: None,
            object: None,
            tool_calls: vec![tool_call],
            thinking: None,
            ..Default::default()
        };

        let second_response = LlmGatewayResponse {
            content: Some("After tool".to_string()),
            object: None,
            tool_calls: vec![],
            thinking: None,
            ..Default::default()
        };

        let gateway = Arc::new(MockGateway::new(vec![first_response, second_response]));
        let tracer = Arc::new(TracerSystem::default());
        let broker = LlmBroker::new("test-model", gateway, Some(tracer.clone()));

        let tool = MockTool {
            name: "test_tool".to_string(),
            result: serde_json::json!({"result": "success"}),
        };
        let tools: Vec<Box<dyn LlmTool>> = vec![Box::new(tool)];

        let messages = vec![LlmMessage::user("Use tool")];
        let correlation_id = "tool-test-456";

        let result = broker
            .generate(&messages, Some(&tools), None, Some(correlation_id.to_string()))
            .await
            .unwrap();

        assert_eq!(result, "After tool");

        // Should have: 2 LLM calls, 2 LLM responses, 1 tool call
        assert_eq!(tracer.len(), 5);

        // Verify all events share the same correlation ID
        let summaries = tracer.get_event_summaries(None, None, None);
        for summary in &summaries {
            assert!(summary.contains(correlation_id));
        }
    }
}
