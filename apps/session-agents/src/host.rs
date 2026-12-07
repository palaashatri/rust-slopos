//! The queue of dialogs the agents asked for, and the rules of the
//! `PromptCommand` protocol (see `slopos_services::agents`). Plain logic with
//! no window, tested without X.
//!
//! One dialog is on screen at a time. A dialog that is waiting its turn has
//! already been accepted: the agent waits only a few seconds for the receipt,
//! and the receipt means "held for an answer", not "on screen".

use std::collections::VecDeque;

use slopos_services::agents::{DialogAnswer, DialogSpec, PromptCommand};
use tokio::sync::{oneshot, watch};

/// A dialog waiting for its turn, or on screen.
pub struct Pending {
    pub id: u64,
    pub spec: DialogSpec,
    /// Answers the agent. Dropping it without an answer cancels the request.
    pub reply: oneshot::Sender<DialogAnswer>,
    /// Turns true when the agent no longer wants the dialog.
    pub withdrawn: watch::Receiver<bool>,
}

#[derive(Default)]
pub struct Host {
    queue: VecDeque<Pending>,
    /// The dialog on screen, if any.
    current: Option<u64>,
    /// A `Close` arrived for the dialog on screen.
    current_closed: bool,
}

impl Host {
    /// Take in one command from an agent.
    pub fn receive(&mut self, command: PromptCommand) {
        match command {
            PromptCommand::Show {
                id,
                spec,
                reply,
                withdrawn,
                accepted,
            } => {
                if *withdrawn.borrow() {
                    // Already over: the dropped reply is the agent's answer, and
                    // the receipt says it was not shown.
                    drop(reply);
                    let _ = accepted.send(false);
                    return;
                }
                let _ = accepted.send(true);
                self.queue.push_back(Pending {
                    id,
                    spec,
                    reply,
                    withdrawn,
                });
            }
            PromptCommand::Close { id } => {
                if self.current == Some(id) {
                    self.current_closed = true;
                } else {
                    // Dropping the entry drops its reply.
                    self.queue.retain(|pending| pending.id != id);
                }
            }
        }
    }

    /// The next dialog to show, skipping any that were withdrawn while they
    /// waited. It becomes the current dialog.
    pub fn next(&mut self) -> Option<Pending> {
        while let Some(pending) = self.queue.pop_front() {
            if *pending.withdrawn.borrow() {
                continue;
            }
            self.current = Some(pending.id);
            self.current_closed = false;
            return Some(pending);
        }
        None
    }

    /// The current dialog was answered or closed.
    pub fn finish(&mut self) {
        self.current = None;
        self.current_closed = false;
    }

    /// Whether the dialog on screen must close without an answer: its agent
    /// closed it or withdrew it.
    pub fn must_close(&self, withdrawn: &watch::Receiver<bool>) -> bool {
        self.current_closed || *withdrawn.borrow()
    }

    #[cfg(test)]
    fn queued(&self) -> Vec<u64> {
        self.queue.iter().map(|pending| pending.id).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Sent {
        command: PromptCommand,
        receipt: oneshot::Receiver<bool>,
        answer: oneshot::Receiver<DialogAnswer>,
        withdraw: watch::Sender<bool>,
    }

    fn show(id: u64, withdrawn: bool) -> Sent {
        let (reply, answer) = oneshot::channel();
        let (accepted, receipt) = oneshot::channel();
        let (withdraw, watcher) = watch::channel(withdrawn);
        Sent {
            command: PromptCommand::Show {
                id,
                spec: DialogSpec {
                    title: format!("dialog {id}"),
                    message: String::new(),
                    buttons: vec!["Cancel".into(), "OK".into()],
                    field: None,
                },
                reply,
                withdrawn: watcher,
                accepted,
            },
            receipt,
            answer,
            withdraw,
        }
    }

    fn receive(
        host: &mut Host,
        sent: Sent,
    ) -> (
        oneshot::Receiver<bool>,
        oneshot::Receiver<DialogAnswer>,
        watch::Sender<bool>,
    ) {
        host.receive(sent.command);
        (sent.receipt, sent.answer, sent.withdraw)
    }

    #[test]
    fn a_waiting_dialog_is_accepted_at_once_and_shown_in_order() {
        let mut host = Host::default();
        let (first, _a1, _w1) = receive(&mut host, show(1, false));
        let (second, _a2, _w2) = receive(&mut host, show(2, false));
        assert_eq!(first.blocking_recv(), Ok(true));
        assert_eq!(
            second.blocking_recv(),
            Ok(true),
            "held for an answer counts"
        );
        assert_eq!(host.next().map(|p| p.id), Some(1));
        host.finish();
        assert_eq!(host.next().map(|p| p.id), Some(2));
        assert!(host.next().is_none());
    }

    #[test]
    fn a_withdrawn_dialog_is_refused_and_its_reply_dropped() {
        let mut host = Host::default();
        let (receipt, mut answer, _w) = receive(&mut host, show(1, true));
        assert_eq!(receipt.blocking_recv(), Ok(false));
        assert!(answer.try_recv().is_err());
        assert!(host.next().is_none());
    }

    #[test]
    fn a_dialog_withdrawn_while_waiting_is_skipped() {
        let mut host = Host::default();
        let (_r1, _a1, w1) = receive(&mut host, show(1, false));
        let (_r2, _a2, _w2) = receive(&mut host, show(2, false));
        w1.send_replace(true);
        assert_eq!(host.next().map(|p| p.id), Some(2));
    }

    #[test]
    fn closing_a_waiting_dialog_removes_it_and_cancels_its_request() {
        let mut host = Host::default();
        let (_r, mut answer, _w) = receive(&mut host, show(7, false));
        host.receive(PromptCommand::Close { id: 7 });
        assert!(host.queued().is_empty());
        assert!(matches!(
            answer.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
    }

    #[test]
    fn closing_the_dialog_on_screen_marks_it_and_a_new_one_clears_the_mark() {
        let mut host = Host::default();
        let (_r1, _a1, _w1) = receive(&mut host, show(1, false));
        let (_r2, _a2, _w2) = receive(&mut host, show(2, false));
        let current = host.next().unwrap();
        assert!(!host.must_close(&current.withdrawn));
        host.receive(PromptCommand::Close { id: 1 });
        assert!(host.must_close(&current.withdrawn));
        assert_eq!(host.queued(), vec![2], "another dialog is untouched");
        host.finish();
        let next = host.next().unwrap();
        assert!(!host.must_close(&next.withdrawn));
    }

    #[test]
    fn withdrawal_closes_the_dialog_on_screen_without_a_close_command() {
        let mut host = Host::default();
        let (_r, _a, withdraw) = receive(&mut host, show(1, false));
        let current = host.next().unwrap();
        assert!(!host.must_close(&current.withdrawn));
        withdraw.send_replace(true);
        assert!(host.must_close(&current.withdrawn));
    }

    #[test]
    fn closing_an_unknown_dialog_changes_nothing() {
        let mut host = Host::default();
        let (_r, _a, _w) = receive(&mut host, show(1, false));
        host.receive(PromptCommand::Close { id: 99 });
        assert_eq!(host.queued(), vec![1]);
    }
}
