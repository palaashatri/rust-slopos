//! SLOPOS session agents.
//!
//! Registers the NetworkManager secret agent (Wi-Fi and VPN passwords) and
//! the BlueZ pairing agent (PINs, passkeys and confirmations) on the system
//! bus, and draws their requests as toolkit dialogs, one at a time. A window
//! exists only while a dialog is on screen; between dialogs the process
//! blocks on its inbox and uses no CPU. Typed secrets go back to the agent
//! that asked and are never logged.
//!
//! The session starts it as an optional child, so a machine without
//! NetworkManager or BlueZ keeps working and the system's own behaviour is
//! unchanged there.

mod host;
mod view;

use std::sync::{mpsc, Arc, Mutex};

use accesskit::TreeUpdate;
use slopos_services::agents::{serve_session_agents, DialogAnswer, PromptCommand};
use slopos_ui::event::Event;
use slopos_ui::platform::{self, App, Control, Proxy, WindowOptions};
use slopos_ui::render::RasterSurface;
use tokio::sync::{oneshot, watch};

use host::{Host, Pending};
use view::{AgentView, Outcome};

const APP_ID: &str = "slopos-session-agents";

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// What the agents' side sends the window thread.
enum Message {
    Command(PromptCommand),
    /// A dialog was withdrawn; look again at the dialog on screen.
    Withdrawn,
}

/// The agents' side of the UI: a queue plus the open window's proxy, so a
/// message wakes the window.
struct Notifier {
    sender: mpsc::Sender<Message>,
    proxy: Mutex<Option<Proxy>>,
}

impl Notifier {
    fn send(&self, message: Message) -> bool {
        let sent = self.sender.send(message).is_ok();
        if let Some(proxy) = lock(&self.proxy).as_ref() {
            proxy.wake();
        }
        sent
    }
}

/// State shared by the window thread and the open window.
struct Shared {
    host: Mutex<Host>,
    inbox: Mutex<mpsc::Receiver<Message>>,
    notifier: Arc<Notifier>,
}

impl Shared {
    fn apply(&self, message: Message) {
        match message {
            Message::Command(command) => lock(&self.host).receive(command),
            Message::Withdrawn => {}
        }
    }

    /// Take in everything that has arrived, without waiting.
    fn drain(&self) {
        while let Ok(message) = lock(&self.inbox).try_recv() {
            self.apply(message);
        }
    }

    /// The next message, blocking until one arrives. No polling.
    fn wait(&self) -> bool {
        match lock(&self.inbox).recv() {
            Ok(message) => {
                self.apply(message);
                true
            }
            Err(_) => false,
        }
    }
}

struct DialogWindow {
    view: AgentView,
    /// Answers the agent; taken once.
    reply: Option<oneshot::Sender<DialogAnswer>>,
    withdrawn: watch::Receiver<bool>,
    shared: Arc<Shared>,
}

impl DialogWindow {
    fn answer(&mut self, answer: DialogAnswer, control: &mut Control) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(answer);
        }
        control.quit();
    }
}

impl App for DialogWindow {
    fn event(&mut self, event: &Event, control: &mut Control) {
        match event {
            Event::Wake => {
                self.shared.drain();
                if lock(&self.shared.host).must_close(&self.withdrawn) {
                    // The agent no longer wants it: no answer.
                    self.reply.take();
                    control.quit();
                }
            }
            Event::CloseRequested => self.answer(DialogAnswer::Dismissed, control),
            _ => match self.view.handle(event) {
                Outcome::Ignored => {}
                Outcome::Changed => control.request_redraw(),
                Outcome::Answer(answer) => self.answer(answer, control),
            },
        }
    }

    fn paint(&mut self, surface: &RasterSurface) {
        self.view.paint(surface);
    }

    fn accessibility(&self) -> Option<TreeUpdate> {
        Some(self.view.accessibility())
    }
}

/// Show one dialog until it is answered or closed.
fn show(pending: Pending, shared: &Arc<Shared>) {
    let mut view = AgentView::new(&pending.spec);
    let (width, height) = view.layout();
    let mut options = WindowOptions::new(&pending.spec.title, APP_ID, width, height);
    options.resizable = false;
    let app = DialogWindow {
        view,
        reply: Some(pending.reply),
        withdrawn: pending.withdrawn,
        shared: Arc::clone(shared),
    };
    let notifier = Arc::clone(&shared.notifier);
    let result = platform::run(options, app, move |proxy| {
        // Messages sent before the window had a proxy are handled now.
        proxy.wake();
        *lock(&notifier.proxy) = Some(proxy);
    });
    *lock(&shared.notifier.proxy) = None;
    lock(&shared.host).finish();
    if let Err(error) = result {
        log::error!("cannot show an agent dialog: {error}");
    }
}

/// The agents' thread: serves both agents and forwards their commands to the
/// window thread. Exits the process when an agent ends, so the session
/// restarts it after its back-off.
fn run_agents(notifier: Arc<Notifier>) {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            log::error!("cannot start the agent runtime: {error}");
            std::process::exit(1);
        }
    };
    runtime.block_on(async move {
        let (presenter, mut commands) = tokio::sync::mpsc::channel(16);
        let mut agents = match serve_session_agents(presenter).await {
            Ok(agents) => agents,
            Err(error) => {
                log::error!("cannot reach the system bus: {error}");
                std::process::exit(1);
            }
        };
        loop {
            tokio::select! {
                command = commands.recv() => {
                    let Some(command) = command else { return };
                    if let PromptCommand::Show { withdrawn, .. } = &command {
                        // Wake the window when this dialog is withdrawn, so it
                        // closes without a Close command.
                        let mut watcher = withdrawn.clone();
                        let notifier = Arc::clone(&notifier);
                        tokio::spawn(async move {
                            let _ = watcher.wait_for(|value| *value).await;
                            notifier.send(Message::Withdrawn);
                        });
                    }
                    if !notifier.send(Message::Command(command)) {
                        return;
                    }
                }
                ended = agents.wait() => {
                    match ended {
                        Ok(()) => log::warn!("the session agents ended"),
                        Err(error) => log::error!("a session agent failed: {error}"),
                    }
                    std::process::exit(1);
                }
            }
        }
    });
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let (sender, receiver) = mpsc::channel();
    let notifier = Arc::new(Notifier {
        sender,
        proxy: Mutex::new(None),
    });
    let shared = Arc::new(Shared {
        host: Mutex::new(Host::default()),
        inbox: Mutex::new(receiver),
        notifier: Arc::clone(&notifier),
    });
    let agents = Arc::clone(&notifier);
    std::thread::spawn(move || run_agents(agents));
    // The window thread blocks until an agent asks for something.
    while shared.wait() {
        shared.drain();
        loop {
            let next = lock(&shared.host).next();
            let Some(pending) = next else { break };
            show(pending, &shared);
            shared.drain();
        }
    }
}
