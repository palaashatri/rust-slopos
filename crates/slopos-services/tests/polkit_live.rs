//! The agent against a real polkitd and its setuid helper.
//! `scripts/qa/polkit-runtime.sh` sets up what these need and runs them.

use std::process::Command;
use std::sync::Arc;

use slopos_services::polkit::agent::{
    process_subject, AgentService, PromptReply, PromptSink, UiCommand, Zeroizing, AGENT_OBJECT_PATH,
};
use slopos_services::polkit::helper::PamHelper;

const ACTION: &str = "org.slopos.qa.authenticate";

/// Answers each password prompt with the next of `answers`.
struct Typist(std::sync::Mutex<Vec<Option<String>>>);

impl PromptSink for Typist {
    fn send(&self, command: UiCommand) -> bool {
        if let UiCommand::Prompt(prompt) = command {
            let answer = self.0.lock().unwrap().remove(0);
            let _ = prompt.reply.send(match answer {
                Some(password) => PromptReply::Password(Zeroizing::new(password)),
                None => PromptReply::Cancel,
            });
        }
        true
    }
}

fn password() -> String {
    std::env::var("SLOPOS_QA_PASSWORD").expect("run by scripts/qa/polkit-runtime.sh")
}

/// Ask polkit to authorise this process, with the agent answering. Returns
/// pkcheck's exit status: 0 authorised, 3 the dialog was dismissed.
async fn check(answers: Vec<Option<String>>) -> i32 {
    let connection = zbus::Connection::system().await.unwrap();
    let sink = Arc::new(Typist(std::sync::Mutex::new(answers)));
    let helper = Arc::new(PamHelper::installed().expect("the polkit helper is installed"));
    let service = if std::env::var_os("SLOPOS_QA_SESSION").is_some() {
        // As on a desktop: registered for the login session.
        AgentService::start(connection, sink, helper, AGENT_OBJECT_PATH).await
    } else {
        // No login session to serve, so for this process only.
        let subject = process_subject().unwrap();
        AgentService::start_for(connection, sink, helper, AGENT_OBJECT_PATH, subject).await
    }
    .expect("the agent registers with polkit");
    let pid = std::process::id().to_string();
    let status = tokio::task::spawn_blocking(move || {
        Command::new("pkcheck")
            .args([
                "--action-id",
                ACTION,
                "--allow-user-interaction",
                "--process",
                &pid,
            ])
            .status()
            .unwrap()
    })
    .await
    .unwrap();
    service.stop().await.unwrap();
    status.code().unwrap_or(-1)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a real polkitd; see scripts/qa/polkit-runtime.sh"]
async fn the_right_password_authorises() {
    assert_eq!(check(vec![Some(password())]).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a real polkitd; see scripts/qa/polkit-runtime.sh"]
async fn a_wrong_password_can_be_retried() {
    assert_eq!(check(vec![Some("wrong".into()), Some(password())]).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a real polkitd; see scripts/qa/polkit-runtime.sh"]
async fn closing_the_dialog_dismisses_the_request() {
    assert_eq!(check(vec![None]).await, 3);
}
