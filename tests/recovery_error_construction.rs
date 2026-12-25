//! Applications can build typed recovery errors in memory, without a gateway or I/O.
//! Microgentic runs the same cases from `contracts/recovery_error_construction_v1.json`.
use mojentic::{
    error::MojenticError,
    llm::recovery::{
        Category, CompletionDecodeError, Failure, Operation, Outcome, Provider, RecoveryError,
    },
};
use serde_json::{Value, json};
use std::{error::Error, io};

fn provider(name: &str) -> Provider {
    match name {
        "ollama" => Provider::Ollama,
        "omlx" => Provider::Omlx,
        "open_ai" => Provider::OpenAi,
        other => panic!("unknown provider {other}"),
    }
}

fn operation(name: &str) -> Operation {
    match name {
        "ordinary" => Operation::Ordinary,
        "structured" => Operation::Structured,
        "streaming" => Operation::Streaming,
        other => panic!("unknown operation {other}"),
    }
}

fn category(name: &str) -> Category {
    match name {
        "transport" => Category::Transport,
        "http" => Category::Http,
        "protocol" => Category::Protocol,
        other => panic!("unknown category {other}"),
    }
}

fn build(case: &Value, private: &str) -> Failure {
    let text = |key: &str| case[key].as_str().expect("case text");
    let failure = Failure::new(
        provider(text("provider")),
        operation(text("operation")),
        category(text("category")),
    );
    let private = || io::Error::other(private.to_owned());
    match text("cause") {
        "none" => failure,
        "output_limit" => failure.with_cause(CompletionDecodeError::Length),
        "io_error_with_output_limit" => {
            failure.with_cause(io::Error::other(CompletionDecodeError::Length))
        }
        "io_error_with_private_text" => failure.with_cause(private()),
        "private_text_then_output_limit" => {
            failure.with_cause(private()).with_cause(CompletionDecodeError::Length)
        }
        other => panic!("unknown cause {other}"),
    }
}

/// The output limit, direct or inside an I/O error, as a caller finds it.
fn output_limit<'a>(
    cause: &'a (dyn Error + Send + Sync + 'static),
) -> Option<&'a CompletionDecodeError> {
    cause.downcast_ref().or_else(|| {
        cause
            .downcast_ref::<io::Error>()?
            .get_ref()?
            .downcast_ref::<CompletionDecodeError>()
    })
}

#[test]
fn a_caller_builds_each_contract_case_and_reads_back_its_typed_cause() {
    let contract: Value =
        serde_json::from_str(include_str!("contracts/recovery_error_construction_v1.json"))
            .expect("contract");
    assert_eq!(contract["version"], "recovery-error-construction-v1");
    let private = contract["private_text"].as_str().expect("private text");
    let cases = contract["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 5);

    for case in cases {
        let name = &case["name"];
        let failure = build(case, private);

        let cause = failure.inspect_cause();
        match case["cause"].as_str().expect("cause") {
            "none" => assert!(cause.is_none(), "{name}"),
            "io_error_with_private_text" => {
                let cause = cause.expect("cause");
                assert!(output_limit(cause).is_none(), "{name}");
                assert_eq!(cause.to_string(), private, "{name}");
            }
            _ => assert_eq!(
                output_limit(cause.expect("cause")),
                Some(&CompletionDecodeError::Length),
                "{name}"
            ),
        }

        let mut expected = contract["new_failure"].clone();
        for key in ["provider", "operation", "category"] {
            expected[key] = case[key].clone();
        }
        assert_eq!(serde_json::to_value(&failure).expect("json"), expected, "{name}");

        let error = MojenticError::Recovery(Box::new(RecoveryError {
            stream_metrics: None,
            outcome: Outcome::Interrupted,
            failure: Box::new(failure.clone()),
            history: vec![failure],
        }));
        let MojenticError::Recovery(recovery) = &error else {
            unreachable!()
        };
        let safe = [
            format!("{error:?}"),
            error.to_string(),
            serde_json::to_string(recovery).expect("json"),
        ];
        for output in safe {
            assert!(!output.contains(private), "{name}: {output}");
        }
        assert_eq!(
            serde_json::to_value(recovery).expect("json"),
            json!({"outcome": "interrupted", "failure": expected, "history": [expected]}),
            "{name}"
        );
    }
}
