//! OpenAI Responses API: a tool call in two rounds
//!
//! The second lookup needs the result of the first, so the model calls the tool in
//! two rounds and then answers. The example does this twice: first with an ordinary
//! call, then with a stream. It prints the token usage of every request. When the
//! model reasons, its reasoning goes back to the API in each later round, and the
//! example prints a line if the API did not use it.
//!
//! This example calls the live API and uses tokens.
//!
//! ```bash
//! export OPENAI_API_KEY="sk-..."
//! cargo run --example openai_responses_tools -- gpt-6.2-sol
//! ```

use async_trait::async_trait;
use futures::StreamExt;
use mojentic::llm::gateway::{CompletionConfig, ReasoningEffort};
use mojentic::llm::gateways::OpenAIGateway;
use mojentic::llm::tools::{FunctionDescriptor, LlmTool, ToolDescriptor, ToolRunCtx};
use mojentic::llm::{LlmBroker, LlmMessage};
use mojentic::tracer::{EventStore, LlmResponseTracerEvent, TracerEvent, TracerSystem};
use mojentic::MojenticError;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;

#[derive(Clone)]
struct LookupBalance;

#[async_trait]
impl LlmTool for LookupBalance {
    async fn run(
        &self,
        args: &HashMap<String, Value>,
        _ctx: &ToolRunCtx,
    ) -> Result<Value, MojenticError> {
        let account = args
            .get("account")
            .and_then(Value::as_i64)
            .ok_or_else(|| MojenticError::ToolError("account must be an integer".into()))?;
        let balance = (account * 7919) % 1000;
        println!("  tool: lookup_balance({account}) = {balance}");
        Ok(json!(balance))
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            r#type: "function".to_string(),
            function: FunctionDescriptor {
                name: "lookup_balance".to_string(),
                description: "Return the balance in cents for an account number".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {"account": {"type": "integer"}},
                    "required": ["account"],
                }),
            },
        }
    }

    fn clone_box(&self) -> Box<dyn LlmTool> {
        Box::new(self.clone())
    }
}

/// Print what the provider reported for one request.
fn report(event: &dyn TracerEvent) {
    let response = event.as_any().and_then(|event| event.downcast_ref::<LlmResponseTracerEvent>());
    let Some(evidence) = response.map(|response| &response.evidence) else {
        return;
    };
    let usage = evidence.usage.clone().unwrap_or_default();
    println!(
        "\n  {}: {} input, {} output ({} reasoning)",
        evidence.finish_reason.as_deref().unwrap_or("no finish reason"),
        usage["input_tokens"],
        usage["output_tokens"],
        usage["output_tokens_details"]["reasoning_tokens"],
    );
    if let Some(removed) = evidence.metadata.get("input_transformations") {
        println!("  reasoning not used: {removed}");
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = std::env::args()
        .nth(1)
        .ok_or("usage: cargo run --example openai_responses_tools -- <model>")?;

    let store = EventStore::new(Some(Arc::new(report)));
    let tracer = Arc::new(TracerSystem::new(Some(Arc::new(store)), true));
    let broker = LlmBroker::new(&model, Arc::new(OpenAIGateway::new()), Some(tracer));
    let tools: Vec<Box<dyn LlmTool>> = vec![Box::new(LookupBalance)];
    let config = CompletionConfig {
        max_tokens: Some(2000),
        reasoning_effort: Some(ReasoningEffort::Medium),
        ..Default::default()
    };
    let messages = [LlmMessage::user(
        "Account numbers are primes. Look up the account whose number is the third prime after \
         1000. Then look up the account whose number is the next prime after that balance. \
         Make one lookup at a time, and report both balances in one sentence.",
    )];

    println!("Ordinary call with {model}");
    let answer = broker.generate(&messages, Some(&tools), Some(config.clone()), None).await?;
    println!("  answer: {answer}");

    println!("\nStream with {model}");
    let mut stream = broker.generate_stream(&messages, Some(&tools), Some(config), None);
    while let Some(text) = stream.next().await {
        print!("{}", text?);
        std::io::stdout().flush()?;
    }
    Ok(())
}
