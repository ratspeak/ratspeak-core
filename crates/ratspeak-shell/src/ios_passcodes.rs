//! A host in the iOS packet tunnel has not the memory to stretch a passcode
//! beside a busy network, so it asks the app that has it.

use ratspeak_ipc_client::{CallReply, ErrorBody, HostLink, scrub};
use ratspeak_vault::assist::{self, Answer, Ask};
use serde_json::{Value, json};

/// Calls the host, stretching what it asks for on the way.
pub async fn call(link: &HostLink, name: &str, mut args: Value) -> Result<CallReply, ErrorBody> {
    if !assist::carries_passcode(&args) {
        return link.call(name, args).await;
    }
    let mut answers: Vec<Answer> = Vec::new();
    let mut calls = 1;
    let reply = loop {
        let mut sent = args.clone();
        if !answers.is_empty() {
            sent[assist::ANSWERS] = json!(answers);
        }
        let refused = match link.call(name, sent).await {
            Err(refused) if refused.stretch.is_some() && calls < assist::MAX_CALLS => refused,
            reply => break reply,
        };
        let Some(more) = stretch(&args, &refused).await else {
            break Err(refused);
        };
        answers.extend(more);
        calls += 1;
    };
    scrub(&mut args);
    reply
}

async fn stretch(args: &Value, refused: &ErrorBody) -> Option<Vec<Answer>> {
    let asks: Vec<Ask> = serde_json::from_value(refused.stretch.clone()?).ok()?;
    let mut args = args.clone();
    tokio::task::spawn_blocking(move || {
        let answers = assist::answer(&args, &asks).ok();
        scrub(&mut args);
        answers
    })
    .await
    .ok()?
}
