//! The IntelliSense worker process (`shaderpaint --worker`) through the app's client: answers, and the kill and
//! restart when it crashes or hangs.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use shaderpaint_core::language::{Answer, CompletionItem, LanguageClient, Position, Query, SignatureInfo};

const DOCUMENT: &str = "struct Image { uint __Slot; float2 Size; float2 TexelSize; float4 Sample(float2 uv) { return 0; } float4 Load(int2 pixel) { return 0; } };
static Image Input;
static float Gain;
float4 Brighten(float4 color, float amount) { return color * amount; }
float4 Main(uint2 pixel, float2 uv)
{
    float4 color = Input.
    return Brighten(color,
}
";

fn arguments() -> Vec<String> {
    ["-HV", "2021", "-T", "cs_6_6"].map(String::from).to_vec()
}

fn client() -> LanguageClient {
    LanguageClient::new(PathBuf::from(env!("CARGO_BIN_EXE_shaderpaint")))
}

/// Polls until the request is answered (or the test times out).
fn wait(client: &mut LanguageClient, id: u64) -> Result<Answer, String> {
    let started: Instant = Instant::now();
    loop {
        for (answered, result) in client.poll() {
            if answered == id {
                return result;
            }
        }
        assert!(started.elapsed() < Duration::from_secs(30), "no answer for request {id}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn complete(client: &mut LanguageClient, line: u32, column: u32) -> Vec<String> {
    complete_in(client, DOCUMENT, line, column)
}

fn complete_in(client: &mut LanguageClient, document: &str, line: u32, column: u32) -> Vec<String> {
    let id: u64 = client.request("test", document, &arguments(), Query::Complete(Position { line, column }));
    match wait(client, id) {
        Ok(Answer::Completions(items)) => items.into_iter().map(|item: CompletionItem| item.label).collect(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn completes_members_globals_hovers_and_signatures() {
    let mut client: LanguageClient = client();
    let members: Vec<String> = complete(&mut client, 7, 26);
    for expected in ["Sample", "Load", "Size", "TexelSize"] {
        assert!(members.contains(&expected.to_string()), "{expected} missing from {members:?}");
    }
    // A statement waiting for an expression: globals, plus the intrinsics the worker adds
    let open_statement: String = DOCUMENT.replace(
        "Input.
", "
",
    );
    let globals: Vec<String> = complete_in(&mut client, &open_statement, 7, 20);
    for expected in ["Gain", "Brighten", "lerp"] {
        assert!(globals.contains(&expected.to_string()), "{expected} missing");
    }
    let id: u64 = client.request("test", DOCUMENT, &arguments(), Query::Hover(Position { line: 3, column: 14 }));
    match wait(&mut client, id) {
        Ok(Answer::Hover(Some(hover))) => {
            assert!(hover.declaration.contains("float") || hover.type_name.contains("float"), "{hover:?}")
        }
        other => panic!("{other:?}"),
    }
    // At the callee's name (DXC's signature help resolves the name, not the caret)
    let call: String = DOCUMENT.replace(
        "Input.
", "0;
",
    );
    let id: u64 = client.request("test", &call, &arguments(), Query::Signatures(Position { line: 8, column: 12 }));
    match wait(&mut client, id) {
        Ok(Answer::Signatures(signatures)) => {
            let signature: &SignatureInfo = signatures.first().expect("a signature");
            assert_eq!(signature.parameters.len(), 2, "{signature:?}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(client.restarts, 0);
}

#[test]
fn a_crashed_worker_is_replaced() {
    let mut client: LanguageClient = client();
    let id: u64 = client.request("test", DOCUMENT, &arguments(), Query::Crash);
    assert!(wait(&mut client, id).is_err());
    assert_eq!(client.restarts, 1);
    assert!(complete(&mut client, 7, 26).contains(&"Sample".to_string()), "the next worker answers");
}

#[test]
fn a_hung_worker_is_killed_at_the_deadline() {
    let mut client: LanguageClient = client();
    client.deadline = Duration::from_millis(1500);
    let id: u64 = client.request("test", DOCUMENT, &arguments(), Query::Hang);
    let started: Instant = Instant::now();
    let error: String = wait(&mut client, id).expect_err("hung");
    assert!(error.contains("didn't answer"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(client.restarts, 1);
    assert!(complete(&mut client, 7, 26).contains(&"Load".to_string()), "the next worker answers");
}
