//! The rules of OPENAI-RESPONSES.md for streams, through both streaming APIs.
#[path = "support/mod.rs"]
pub mod boundary;
#[path = "support/responses.rs"]
pub mod responses;

use futures::StreamExt;
use mojentic::MojenticError;
use mojentic::llm::gateway::{CompletionConfig, LlmGateway, StreamChunk, StreamMetrics};
use mojentic::llm::recovery::{Category, CompletionDecodeError};
use mojentic::llm::stream_timing::StreamClock;
use mojentic::llm::{
    ChatSession, LlmBroker, LlmMessage, LlmToolCall, NativeItems, ResponseEvidence, StreamEvent,
    StreamEventError,
};
use responses::*;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Everything that one stream yielded.
#[derive(Default)]
struct Played {
    text: String,
    calls: Vec<LlmToolCall>,
    evidence: Option<ResponseEvidence>,
    native_items: Option<NativeItems>,
    metrics: Option<StreamMetrics>,
    error: Option<Failure>,
}
#[derive(Debug)]
enum Failure {
    Legacy(MojenticError),
    Event(StreamEventError),
}

/// The three ways to stream that the Responses API supports.
const MODES: [Mode; 3] = [Mode::Legacy, Mode::Recovery, Mode::Events];
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Legacy,
    Recovery,
    Events,
}

fn hello() -> Vec<LlmMessage> {
    vec![LlmMessage::user("hello")]
}
fn config() -> CompletionConfig {
    CompletionConfig::default()
}
fn gateway(server: &Server, mode: Mode) -> Arc<dyn LlmGateway> {
    match mode {
        Mode::Recovery => Arc::new(server.recovering()),
        Mode::Legacy | Mode::Events => Arc::new(server.gateway()),
    }
}
async fn play(server: &Server, mode: Mode) -> Played {
    read_stream(gateway(server, mode).as_ref(), mode).await
}
async fn read_stream(gateway: &dyn LlmGateway, mode: Mode) -> Played {
    let mut played = Played::default();
    let (messages, config) = (hello(), config());
    if mode == Mode::Events {
        let events = gateway.complete_stream_events(MODEL, &messages, &config);
        let mut events = events.expect("event stream");
        while let Some(event) = events.next().await {
            match event {
                StreamEvent::Content(text) => played.text.push_str(&text),
                StreamEvent::Metrics(metrics) => played.metrics = Some(metrics),
                StreamEvent::Completed(evidence) => played.evidence = Some(evidence),
                StreamEvent::Error(error) => played.error = Some(Failure::Event(error)),
                _ => unreachable!("no other event"),
            }
        }
        return played;
    }
    let mut chunks = gateway.complete_stream(MODEL, &messages, None, &config);
    while let Some(chunk) = chunks.next().await {
        match chunk {
            Ok(StreamChunk::Content(text)) => played.text.push_str(&text),
            Ok(StreamChunk::ToolCalls(calls)) => played.calls.extend(calls),
            Ok(StreamChunk::Metrics(metrics)) => played.metrics = Some(metrics),
            Ok(StreamChunk::Completed {
                evidence,
                native_items,
            }) => {
                played.evidence = Some(evidence);
                played.native_items = Some(native_items);
            }
            Ok(other) => panic!("unexpected {other:?}"),
            Err(error) => played.error = Some(Failure::Legacy(error)),
        }
    }
    played
}

/// One name for each failure, from each shape that can carry it.
fn reason(played: &Played) -> &'static str {
    match played.error.as_ref().expect("failure") {
        Failure::Event(error) => stream_reason(error),
        Failure::Legacy(MojenticError::IncompleteCompletion(_)) => "incomplete_completion",
        Failure::Legacy(MojenticError::ProviderError(_)) => "provider_error",
        Failure::Legacy(MojenticError::Stream(error)) => stream_reason(error),
        Failure::Legacy(MojenticError::Recovery(error)) => {
            let cause = error.failure.inspect_cause().expect("cause");
            if cause.downcast_ref() == Some(&CompletionDecodeError::Length) {
                return "incomplete_completion";
            }
            match (cause.downcast_ref(), error.failure.category) {
                (Some(MojenticError::Stream(error)), _) => stream_reason(error),
                (_, Category::ProviderResponse) => "provider_error",
                _ if cause.to_string().contains("without terminal proof") => "incomplete_stream",
                _ => panic!("unexpected {error:?}"),
            }
        }
        Failure::Legacy(other) => panic!("unexpected {other:?}"),
    }
}
fn stream_reason(error: &StreamEventError) -> &'static str {
    match error {
        StreamEventError::IncompleteCompletion(_) => "incomplete_completion",
        StreamEventError::IncompleteStream(None) => "incomplete_stream",
        StreamEventError::ProviderError { .. } => "provider_error",
        StreamEventError::UnexpectedToolCalls => "unexpected_tool_calls",
        StreamEventError::InvalidStreamEvent(_) => "invalid_stream_event",
        other => panic!("unexpected {other:?}"),
    }
}
fn before_terminal(name: &str) -> &'static str {
    let (before, _) = read(name).split_once("event: response.completed").expect("terminal event");
    before
}
fn captured_events(name: &str) -> Vec<Value> {
    let data = read(name).lines().filter_map(|line| line.strip_prefix("data: "));
    data.map(|data| serde_json::from_str(data).expect("event")).collect()
}

// Completed streams

#[tokio::test]
async fn text_ends_with_the_completed_event_whatever_the_network_chunks() {
    let captured = captured_events("stream_text.sse").pop().expect("event")["response"].take();
    for mode in MODES {
        for size in [1, 7, 100_000] {
            let server = serve([Reply::Chunks(read("stream_text.sse").into(), size)]);
            let played = play(&server, mode).await;

            let message = captured["output"].as_array().expect("output").last().expect("message");
            assert_eq!(played.text, message["content"][0]["text"].as_str().expect("text"));
            let evidence = played.evidence.expect("evidence");
            assert_eq!(evidence.finish_reason.as_deref(), Some("stop"));
            assert_eq!(evidence.usage.as_ref(), Some(&captured["usage"]));
            assert_eq!(evidence.provider_model.as_deref(), Some(MODEL));
            assert_eq!(evidence.metadata["id"], captured["id"]);
            assert_eq!(played.metrics.expect("metrics").provider_usage, evidence.usage);
            if mode != Mode::Events {
                assert_eq!(played.native_items, Some(native(captured["output"].clone())));
            }

            let body = server.bodies().remove(0);
            assert_eq!(
                body,
                json!({"model": MODEL, "input": [user("hello")], "store": false, "stream": true})
            );
            assert_eq!(server.paths(), ["/v1/responses"]);
        }
    }
}

#[tokio::test]
async fn unknown_events_comments_and_reasoning_are_ignored() {
    let noise = [
        ": comment\n",
        &event("response.hologram.delta", json!({"delta": "ghost"})),
        &event("response.reasoning_summary_text.delta", json!({"delta": "ghost"})),
        &text_delta(""),
        &arguments_delta(""),
    ]
    .concat();
    let end = terminal(&response("tool_round_3"));
    for mode in MODES {
        let body = [&noise, &text_delta("hi"), &noise, &end].map(String::as_str).concat();
        let played = play(&serve([sse(body)]), mode).await;
        assert_eq!(played.text, "hi");
        assert!(played.evidence.is_some());
    }
}

// Tool calls

#[tokio::test]
async fn a_tool_stream_gives_one_call_and_the_complete_native_items() {
    let events = captured_events("stream_tool_call.sse");
    let complete = &events.last().expect("terminal event")["response"]["output"];
    let added = events.iter().find(|event| event["type"] == "response.output_item.added");
    let partial = &added.expect("added event")["item"]["encrypted_content"];
    assert_ne!(&complete[0]["encrypted_content"], partial, "the early value is incomplete");

    for mode in [Mode::Legacy, Mode::Recovery] {
        let server = serve([Reply::Chunks(read("stream_tool_call.sse").into(), 100)]);
        let played = play(&server, mode).await;
        assert_eq!(played.calls.len(), 1);
        let call = &played.calls[0];
        assert_eq!(call.id.as_deref(), Some("call_111e6718d63a45afbb4798f92cebc226"));
        assert_eq!(json!(call.arguments), json!({"account": 1153}));
        assert_eq!(played.native_items, Some(native(complete.clone())));
        let evidence = played.evidence.expect("evidence");
        assert_eq!(evidence.finish_reason.as_deref(), Some("tool_calls"));
    }
}

#[tokio::test]
async fn the_events_api_reports_any_function_call_as_unexpected() {
    let only_terminal = terminal(&response("tool_round_1"));
    for body in [read("stream_tool_call.sse"), &only_terminal] {
        let played = play(&serve([sse(body)]), Mode::Events).await;
        assert_eq!(reason(&played), "unexpected_tool_calls");
    }
}

#[tokio::test]
async fn a_streamed_tool_loop_sends_the_captured_requests() {
    for mode in [Mode::Legacy, Mode::Recovery] {
        let server = serve([
            sse(terminal(&response("tool_round_1"))),
            sse(terminal(&response("tool_round_2"))),
            sse(text_delta("Both balances.") + &terminal(&response("tool_round_3"))),
        ]);
        let tool = LookupBalance::default();
        let (tracer, traces) = tracer();
        let broker = LlmBroker::new(MODEL, gateway(&server, mode), Some(tracer));
        let (tools, messages) = (tool.tools(), [prompt()]);
        let stream = broker.generate_stream(&messages, Some(&tools), None, None);
        let text: Vec<_> = stream.map(|text| text.expect("text")).collect().await;

        assert_eq!(text, ["Both balances."]);
        assert_eq!(server.inputs(), captured_inputs());
        assert_eq!(tool.accounts(), [1153, 857]);

        let traces = traces.lock().expect("traces");
        assert_eq!((traces.calls.len(), traces.replies.len()), (3, 3));
        for (call, (round, reply)) in traces.calls.iter().zip(traces.replies.iter().enumerate()) {
            let captured = response(&format!("tool_round_{}", round + 1));
            assert_eq!(call.metadata["api"], "responses");
            assert_eq!(reply.evidence.metadata["api"], "responses");
            assert_eq!(reply.evidence.usage.as_ref(), Some(&captured["usage"]));
            assert!(reply.evidence.metadata["request_duration_ms"].is_number());
            let finish = if round == 2 { "stop" } else { "tool_calls" };
            assert_eq!(reply.evidence.finish_reason.as_deref(), Some(finish));
            assert!(!json!([call, reply]).to_string().contains("encrypted"));
        }
    }
}

#[tokio::test]
async fn a_legacy_chat_stream_also_names_its_api_in_the_trace() {
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n";
    let server = serve([sse(body)]);
    let (tracer, traces) = tracer();
    let broker = LlmBroker::new("gpt-4o", Arc::new(server.chat_gateway()), Some(tracer));
    let messages = hello();
    broker.generate_stream(&messages, None, None, None).collect::<Vec<_>>().await;

    let traces = traces.lock().expect("traces");
    assert_eq!(traces.calls[0].metadata["api"], "chat_completions");
    assert_eq!(traces.replies[0].evidence.metadata["api"], "chat_completions");
}

#[tokio::test]
async fn a_streamed_session_turn_is_kept_whole_only_when_it_preserves_reasoning() {
    let last = response("tool_round_3");
    let answer = last["output"][0]["content"][0]["text"].as_str().expect("answer");
    let whole = {
        let mut whole = request("tool_round_2")["input"].as_array().expect("input").clone();
        whole.extend(last["output"].as_array().expect("output").clone());
        whole
    };
    let text_only = vec![
        request("tool_round_1")["input"][0].clone(),
        json!({"role": "assistant", "content": answer}),
    ];

    for (preserve_reasoning, mut expected) in [(true, whole), (false, text_only)] {
        let server = serve([
            sse(terminal(&response("tool_round_1"))),
            sse(text_delta(answer) + &terminal(&last)),
            ok(&last),
        ]);
        let broker = LlmBroker::new(MODEL, Arc::new(server.gateway()), None);
        let mut session = ChatSession::builder(broker)
            .tools(LookupBalance::default().tools())
            .completion_config(CompletionConfig {
                preserve_reasoning,
                ..config()
            })
            .build();
        let question = prompt().content.expect("prompt");
        session
            .send_stream(&question)
            .for_each(|text| async { drop(text.expect("text")) })
            .await;
        session.send("Thanks").await.expect("second turn");

        expected.push(user("Thanks"));
        let input = server.inputs().pop().expect("last request");
        assert_eq!(input.as_array().expect("input")[1..], expected);
    }
}

// Streams that do not complete

#[tokio::test]
async fn a_truncated_stream_is_an_incomplete_completion_with_its_evidence() {
    for mode in MODES {
        let server = serve([sse(read("stream_truncated.sse"))]);
        let played = play(&server, mode).await;
        assert_eq!(reason(&played), "incomplete_completion", "{mode:?}");
        assert_eq!(
            played.metrics.expect("metrics").provider_usage.expect("usage")["total_tokens"],
            0
        );
        if let Some(
            Failure::Legacy(MojenticError::IncompleteCompletion(evidence))
            | Failure::Event(StreamEventError::IncompleteCompletion(evidence)),
        ) = played.error
        {
            assert_eq!(evidence.finish_reason.as_deref(), Some("length"));
            let details = &evidence.metadata["incomplete_details"];
            assert_eq!(*details, json!({"reason": "max_output_tokens"}));
        } else {
            assert_eq!(mode, Mode::Recovery);
        }
        assert_eq!(server.paths().len(), 1);
    }
}

#[tokio::test]
async fn a_stream_that_ends_before_its_terminal_line_ends_is_incomplete() {
    // The second cut has the whole terminal object, without the end of its line.
    let cuts = [
        before_terminal("stream_text.sse"),
        read("stream_text.sse").trim_end(),
    ];
    for mode in MODES {
        for cut in cuts {
            let server = serve([sse(cut)]);
            let played = play(&server, mode).await;
            assert_eq!(reason(&played), "incomplete_stream");
            assert!(!played.text.is_empty() && played.evidence.is_none());
            assert_eq!(server.paths().len(), 1);
        }
    }
    for mode in [Mode::Legacy, Mode::Events] {
        assert_eq!(reason(&play(&serve([sse("")]), mode).await), "incomplete_stream");
    }
}

#[tokio::test]
async fn provider_failures_keep_their_error_and_are_not_sent_again() {
    let failed = terminal(&constructed_failure());
    let error =
        event("error", json!({"code": "server_error", "message": "Failed.", "param": null}));
    for mode in MODES {
        for body in [&failed, &error] {
            let server = serve([sse(body)]);
            let played = play(&server, mode).await;
            assert_eq!(reason(&played), "provider_error");
            match played.error.expect("failure") {
                Failure::Legacy(MojenticError::Recovery(error)) => {
                    let code = error.failure.provider_code.expect("code");
                    assert_eq!(code.as_str(), "server_error");
                }
                Failure::Legacy(MojenticError::ProviderError(error))
                | Failure::Event(StreamEventError::ProviderError { error, .. }) => {
                    assert_eq!(error["code"], "server_error");
                    assert!(error["message"].is_string());
                }
                other => panic!("unexpected {other:?}"),
            }
            assert_eq!(server.paths().len(), 1);
        }
    }
}

#[tokio::test]
async fn an_event_that_cannot_be_read_is_invalid() {
    let mut no_arguments = response("tool_round_1");
    no_arguments["output"] = json!([{"type": "function_call", "call_id": "c", "name": "n"}]);
    for body in [
        "data: {broken\n\n".to_string(),
        "data: [DONE]\n\n".to_string(),
        "data: {\"delta\":\"no type\"}\n\n".to_string(),
        terminal(&no_arguments),
        event("response.output_text.delta", json!({"delta": {"not": "text"}})),
    ] {
        for mode in MODES {
            let played = play(&serve([sse(&body)]), mode).await;
            assert_eq!(reason(&played), "invalid_stream_event", "{mode:?} {body}");
        }
    }
}

#[tokio::test]
async fn the_broker_yields_the_failure_once_and_runs_no_tool() {
    let cut = before_terminal("stream_tool_call.sse").to_string();
    let incomplete = terminal(&constructed_incomplete_tool_call());
    let refused = terminal(&constructed_refusal());
    for body in [cut, incomplete, refused, terminal(&constructed_failure())] {
        for mode in [Mode::Legacy, Mode::Recovery] {
            let server = serve([sse(&body)]);
            let tool = LookupBalance::default();
            let broker = LlmBroker::new(MODEL, gateway(&server, mode), None);
            let (tools, messages) = (tool.tools(), hello());
            let stream = broker.generate_stream(&messages, Some(&tools), None, None);
            let items: Vec<_> = stream.collect().await;
            assert!(matches!(items[..], [Err(_)]), "{items:?}");
            assert!(tool.accounts().is_empty());
            assert_eq!(server.paths().len(), 1);
        }
    }
}

#[tokio::test]
async fn an_http_failure_is_the_result_and_nothing_is_sent_again() {
    for mode in MODES {
        let body = read("error_orphan_tool_output.json");
        let server = serve([Reply::Body(400, body.into())]);
        let error = play(&server, mode).await.error.expect("failure");
        match error {
            Failure::Event(StreamEventError::ProviderError { status, error }) => {
                assert_eq!(status, Some(400));
                assert_eq!(error["code"], "validation_error");
            }
            Failure::Legacy(error) => assert!(error.to_string().contains("400"), "{error}"),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(server.paths(), ["/v1/responses"]);
    }
}

// Recovery

#[tokio::test]
async fn a_stream_without_output_is_sent_again_with_an_identical_body() {
    let reasoning = event("response.reasoning_summary_text.delta", json!({"delta": "ghost"}));
    for first in [busy(), Reply::Cut(reasoning)] {
        let server = serve([first, sse(read("stream_text.sse"))]);
        let played = play(&server, Mode::Recovery).await;
        assert!(played.error.is_none() && !played.text.is_empty());
        let bodies = server.raw_bodies();
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0], bodies[1]);
    }
}

#[tokio::test]
async fn a_stream_is_never_sent_again_after_text_or_part_of_a_call() {
    let call = before_terminal("stream_tool_call.sse").to_string();
    for (body, content_bytes, tool_fragments, completed_tool_calls) in [
        (text_delta("partial"), 7, 0, 0),
        (arguments_delta("{"), 0, 1, 0),
        (call, 0, 6, 1),
    ] {
        let server = serve([Reply::Cut(body)]);
        let error = play(&server, Mode::Recovery).await.error.expect("failure");
        let Failure::Legacy(MojenticError::Recovery(error)) = error else {
            panic!("expected a recovery error")
        };
        let observed = error.failure.progress.observed;
        assert_eq!(observed.content_bytes, content_bytes);
        assert_eq!(observed.tool_fragments, tool_fragments);
        assert_eq!(observed.completed_tool_calls, completed_tool_calls);
        assert_eq!(server.paths().len(), 1);
    }
}

// First-token timing

/// Reads 100 ms at dispatch, 125 ms at the first delta and 180 ms at the end.
struct Script(Mutex<Vec<u64>>);
impl StreamClock for Script {
    fn now(&self) -> Duration {
        Duration::from_millis(self.0.lock().expect("clock").pop().expect("three readings"))
    }
}

#[tokio::test]
async fn the_first_token_is_the_first_nonempty_text_or_arguments_delta() {
    for (delta, kind) in [
        (text_delta("a"), "content"),
        (arguments_delta("{"), "tool_call"),
    ] {
        for mode in MODES {
            let body = [
                event("response.output_item.added", json!({"item": {"type": "reasoning"}})),
                event("response.reasoning_summary_text.delta", json!({"delta": "thinking"})),
                text_delta(""),
                arguments_delta(""),
                delta.clone(),
                terminal(&response("tool_round_3")),
            ];
            let server = serve([sse(body.concat())]);
            let clock = Arc::new(Script(Mutex::new(vec![180, 125, 100])));
            let timed = server.gateway().with_stream_clock(clock);
            let gateway: Arc<dyn LlmGateway> = if mode == Mode::Recovery {
                Arc::new(timed.with_recovery(Default::default()).expect("policy"))
            } else {
                Arc::new(timed)
            };
            let metrics = read_stream(gateway.as_ref(), mode).await.metrics.expect("metrics");
            assert_eq!(metrics.time_to_first_token_ms, Some(25));
            assert_eq!(metrics.first_token_kind.as_deref(), Some(kind));
            assert_eq!(metrics.request_duration_ms, Some(80));
        }
    }
}

#[tokio::test]
async fn the_first_token_is_absent_without_text_or_arguments() {
    for mode in MODES {
        let played = play(&serve([sse(read("stream_truncated.sse"))]), mode).await;
        let metrics = played.metrics.expect("metrics");
        assert!(metrics.request_duration_ms.is_some());
        assert_eq!(metrics.time_to_first_token_ms, None);
    }
}

// Private evidence

#[tokio::test]
async fn the_events_api_traces_the_api_and_no_native_items() {
    let server = serve([sse(read("stream_text.sse"))]);
    let (tracer, traces) = tracer();
    let broker = LlmBroker::new(MODEL, Arc::new(server.gateway()), Some(tracer));
    let messages = hello();
    broker.generate_stream_events(&messages, None, None).collect::<Vec<_>>().await;

    let traces = traces.lock().expect("traces");
    assert_eq!(traces.calls[0].metadata["api"], "responses");
    assert_eq!(traces.replies[0].evidence.metadata["api"], "responses");
    assert!(!json!([traces.calls[0], traces.replies[0]]).to_string().contains("encrypted"));
}

#[tokio::test]
async fn failures_chunks_and_logs_omit_native_items() {
    const SENTINEL: &str = "SENTINEL-ENCRYPTED";
    let reasoning = json!({"type": "reasoning", "encrypted_content": SENTINEL});
    let with_reasoning = |mut response: Value| {
        response["output"] = json!([reasoning]);
        terminal(&response)
    };
    let mut untrusted = response("tool_round_1");
    untrusted["output"] = json!([reasoning, {"type": "function_call"}]);
    for body in [
        with_reasoning(response("truncated")),
        with_reasoning(constructed_incomplete_tool_call()),
        event("response.output_item.done", json!({"item": reasoning})),
        format!("data: {{broken {SENTINEL}\n\n"),
        terminal(&untrusted),
    ] {
        for mode in MODES {
            let server = serve([sse(&body), sse(&body)]);
            let (played, log) = with_log(play(&server, mode)).await;
            let error = played.error.expect("failure");
            assert!(!format!("{error:?} {log}").contains(SENTINEL), "{mode:?} {error:?}");
        }
    }

    let server = serve([sse(with_reasoning(response("tool_round_3")))]);
    let (messages, config, gateway) = (hello(), config(), server.gateway());
    let chunks: Vec<_> = gateway.complete_stream(MODEL, &messages, None, &config).collect().await;
    assert!(format!("{chunks:?}").contains("1 item(s)"));
    assert!(!format!("{chunks:?}").contains(SENTINEL));
}
