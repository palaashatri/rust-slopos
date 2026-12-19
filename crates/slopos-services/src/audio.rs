use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use slopos_core::capability::Availability;
use thiserror::Error;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, ChildStdout, Command},
    sync::{mpsc, Mutex},
    task::JoinHandle,
    time::timeout,
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
const MUTATION_TIMEOUT: Duration = Duration::from_secs(5);
/// First wait before the audio watcher reconnects to a server that went away.
const WATCH_RETRY_START: Duration = Duration::from_millis(250);
/// Longest wait between reconnects: while no audio server runs, the watcher
/// must not wake the shell every few seconds.
const WATCH_RETRY_MAX: Duration = Duration::from_secs(30);

/// The wait after `current` for the next reconnect attempt: doubles, capped.
fn next_retry_delay(current: Duration) -> Duration {
    (current * 2).min(WATCH_RETRY_MAX)
}

/// Whether a failure is sent to the shell. An outage is reported once, then
/// again each time the retry delay is at its cap, so the shell is told at most
/// every [`WATCH_RETRY_MAX`] while the server stays away. That also bounds how
/// long the shell can believe a stale healthy state if something else (a
/// volume change) published a snapshot in between.
fn should_report(reported_down: bool, retry_delay: Duration) -> bool {
    !reported_down || retry_delay >= WATCH_RETRY_MAX
}

/// [`should_report`], but never twice in one attempt: a failed read after an
/// event and the end of the subscription are the same outage.
fn report_failure(reported_down: bool, retry_delay: Duration, sent_this_attempt: bool) -> bool {
    !sent_this_attempt && should_report(reported_down, retry_delay)
}
const MAX_COMMAND_OUTPUT: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioDirection {
    Output,
    Input,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    pub index: u32,
    pub name: String,
    pub description: Option<String>,
    pub direction: AudioDirection,
    pub muted: bool,
    pub volume_millipercent: Vec<u32>,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioStream {
    /// The sound server's index for the stream.
    pub index: u32,
    /// The application's name, as it reports it.
    pub application: String,
    /// What it is playing, when it says.
    pub media: Option<String>,
    /// Index of the output device it plays on.
    pub output: u32,
    pub muted: bool,
    pub volume_millipercent: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSnapshot {
    pub revision: u64,
    pub availability: Availability,
    pub default_output: Option<String>,
    pub default_input: Option<String>,
    pub outputs: Vec<AudioDevice>,
    pub inputs: Vec<AudioDevice>,
    /// Applications playing sound now.
    pub streams: Vec<AudioStream>,
}

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("PulseAudio-compatible service is unavailable: {0}")]
    MissingService(String),
    #[error("Audio service disconnected")]
    Disconnected,
    #[error("Audio operation was denied: {0}")]
    PermissionDenied(String),
    #[error("Audio command timed out")]
    Timeout,
    #[error("Audio device is no longer available: {0}")]
    DeviceUnavailable(String),
    #[error("Audio volume must be between 0 and 150 percent")]
    InvalidVolume,
    #[error("Invalid Pactl output: {0}")]
    InvalidOutput(String),
    #[error("Pactl command failed: {0}")]
    CommandFailed(String),
}

impl AudioError {
    pub fn availability(&self) -> Availability {
        match self {
            Self::MissingService(_) => Availability::MissingService,
            Self::Disconnected => Availability::Disconnected,
            Self::PermissionDenied(_) => Availability::PermissionDenied,
            Self::Timeout
            | Self::DeviceUnavailable(_)
            | Self::InvalidVolume
            | Self::InvalidOutput(_)
            | Self::CommandFailed(_) => Availability::Failed,
        }
    }
}

#[derive(Clone)]
pub struct AudioClient {
    executable: PathBuf,
    revision: Arc<AtomicU64>,
    mutation_lock: Arc<Mutex<()>>,
}

pub struct AudioEventStream {
    receiver: mpsc::Receiver<Result<AudioSnapshot, AudioError>>,
    task: Option<JoinHandle<()>>,
}

impl AudioEventStream {
    pub async fn next(&mut self) -> Option<Result<AudioSnapshot, AudioError>> {
        self.receiver.recv().await
    }

    pub async fn close(mut self) {
        self.receiver.close();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for AudioEventStream {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl AudioClient {
    pub fn new() -> Self {
        Self {
            executable: PathBuf::from("pactl"),
            revision: Arc::new(AtomicU64::new(0)),
            mutation_lock: Arc::new(Mutex::new(())),
        }
    }

    pub async fn connect() -> Result<Self, AudioError> {
        Self::connect_with(Self::new()).await
    }

    /// Probes the server with the same JSON form the snapshot uses, so a pactl
    /// without `--format=json` fails here, where a retry can recover it, rather
    /// than on the first snapshot of a connection that looked healthy.
    async fn connect_with(client: Self) -> Result<Self, AudioError> {
        client.run(&["--format=json", "info"]).await?;
        Ok(client)
    }

    pub async fn snapshot(&self) -> Result<AudioSnapshot, AudioError> {
        let result = timeout(MUTATION_TIMEOUT, async {
            let (sinks, sources, info, streams) = tokio::try_join!(
                self.run(&["--format=json", "list", "sinks"]),
                self.run(&["--format=json", "list", "sources"]),
                self.run(&["--format=json", "info"]),
                self.run(&["--format=json", "list", "sink-inputs"]),
            )?;
            let streams = parse_streams(&streams)?;
            let (default_output, default_input) = parse_defaults(&info)?;
            let mut outputs = parse_devices(&sinks, AudioDirection::Output)?;
            let mut inputs = parse_devices(&sources, AudioDirection::Input)?;
            inputs.retain(|device| !device.name.ends_with(".monitor"));
            for device in &mut outputs {
                device.is_default = default_output.as_deref() == Some(&device.name);
            }
            for device in &mut inputs {
                device.is_default = default_input.as_deref() == Some(&device.name);
            }
            Ok((default_output, default_input, outputs, inputs, streams))
        })
        .await
        .map_err(|_| AudioError::Timeout)??;
        let revision = self.revision.fetch_add(1, Ordering::Relaxed) + 1;
        let availability = if result.2.is_empty() && result.3.is_empty() {
            Availability::UnsupportedHardware
        } else {
            Availability::Available
        };
        Ok(AudioSnapshot {
            revision,
            availability,
            default_output: result.0,
            default_input: result.1,
            outputs: result.2,
            inputs: result.3,
            streams: result.4,
        })
    }

    pub fn watch(&self) -> AudioEventStream {
        let client = self.clone();
        let (sender, receiver) = mpsc::channel(16);
        let task = tokio::spawn(async move { client.watch_task(sender).await });
        AudioEventStream {
            receiver,
            task: Some(task),
        }
    }

    pub async fn set_output_volume(
        &self,
        device: &str,
        percent: u32,
    ) -> Result<AudioSnapshot, AudioError> {
        self.set_volume(AudioDirection::Output, device, percent)
            .await
    }

    pub async fn adjust_default_output_volume(
        &self,
        delta_percent: i16,
    ) -> Result<AudioSnapshot, AudioError> {
        let _guard = self.mutation_lock.lock().await;
        let snapshot = self.snapshot().await?;
        let device = snapshot
            .default_output
            .as_deref()
            .ok_or_else(|| AudioError::DeviceUnavailable("default output".to_owned()))?;
        let output = snapshot
            .outputs
            .iter()
            .find(|output| output.name == device)
            .ok_or_else(|| AudioError::DeviceUnavailable(device.to_owned()))?;
        if output.volume_millipercent.is_empty() {
            return Err(AudioError::InvalidOutput(
                "Default output has no channel volume".to_owned(),
            ));
        }
        let average = output
            .volume_millipercent
            .iter()
            .map(|volume| u64::from(*volume))
            .sum::<u64>()
            / output.volume_millipercent.len() as u64;
        let current_percent = ((average + 500) / 1000).min(150) as i16;
        let target_percent =
            (i32::from(current_percent) + i32::from(delta_percent)).clamp(0, 150) as u32;
        self.set_volume_locked(AudioDirection::Output, device, target_percent)
            .await
    }

    pub async fn set_input_volume(
        &self,
        device: &str,
        percent: u32,
    ) -> Result<AudioSnapshot, AudioError> {
        self.set_volume(AudioDirection::Input, device, percent)
            .await
    }

    pub async fn set_output_muted(
        &self,
        device: &str,
        muted: bool,
    ) -> Result<AudioSnapshot, AudioError> {
        self.set_mute(AudioDirection::Output, device, muted).await
    }

    pub async fn toggle_default_output_mute(&self) -> Result<AudioSnapshot, AudioError> {
        let _guard = self.mutation_lock.lock().await;
        let snapshot = self.snapshot().await?;
        let device = snapshot
            .default_output
            .as_deref()
            .ok_or_else(|| AudioError::DeviceUnavailable("default output".to_owned()))?;
        let output = snapshot
            .outputs
            .iter()
            .find(|output| output.name == device)
            .ok_or_else(|| AudioError::DeviceUnavailable(device.to_owned()))?;
        self.set_mute_locked(AudioDirection::Output, device, !output.muted)
            .await
    }

    pub async fn set_input_muted(
        &self,
        device: &str,
        muted: bool,
    ) -> Result<AudioSnapshot, AudioError> {
        self.set_mute(AudioDirection::Input, device, muted).await
    }

    pub async fn set_default_output(&self, device: &str) -> Result<AudioSnapshot, AudioError> {
        self.set_default(AudioDirection::Output, device).await
    }

    pub async fn set_default_input(&self, device: &str) -> Result<AudioSnapshot, AudioError> {
        self.set_default(AudioDirection::Input, device).await
    }

    /// Set one application's volume.
    pub async fn set_stream_volume(
        &self,
        stream: u32,
        percent: u32,
    ) -> Result<AudioSnapshot, AudioError> {
        if percent > 150 {
            return Err(AudioError::InvalidVolume);
        }
        let _guard = self.mutation_lock.lock().await;
        self.ensure_stream(stream).await?;
        let events = ChangeEvents::open(&self.executable)?;
        self.run(&[
            "set-sink-input-volume",
            &stream.to_string(),
            &format!("{percent}%"),
        ])
        .await?;
        self.wait_for_stream(events, stream, |item| {
            item.volume_millipercent
                .iter()
                .all(|volume| volume.abs_diff(percent * 1000) <= 1000)
        })
        .await
    }

    pub async fn set_stream_muted(
        &self,
        stream: u32,
        muted: bool,
    ) -> Result<AudioSnapshot, AudioError> {
        let _guard = self.mutation_lock.lock().await;
        self.ensure_stream(stream).await?;
        let events = ChangeEvents::open(&self.executable)?;
        self.run(&[
            "set-sink-input-mute",
            &stream.to_string(),
            if muted { "1" } else { "0" },
        ])
        .await?;
        self.wait_for_stream(events, stream, |item| item.muted == muted)
            .await
    }

    /// Play an application's sound on another output device.
    pub async fn move_stream(
        &self,
        stream: u32,
        device: &str,
    ) -> Result<AudioSnapshot, AudioError> {
        let _guard = self.mutation_lock.lock().await;
        self.ensure_stream(stream).await?;
        let snapshot = self.snapshot().await?;
        let target = snapshot
            .outputs
            .iter()
            .find(|output| output.name == device)
            .map(|output| output.index)
            .ok_or_else(|| AudioError::DeviceUnavailable(device.to_owned()))?;
        let events = ChangeEvents::open(&self.executable)?;
        self.run(&["move-sink-input", &stream.to_string(), device])
            .await?;
        self.wait_for_stream(events, stream, |item| item.output == target)
            .await
    }

    async fn ensure_stream(&self, stream: u32) -> Result<(), AudioError> {
        let snapshot = self.snapshot().await?;
        if snapshot.streams.iter().any(|item| item.index == stream) {
            Ok(())
        } else {
            Err(AudioError::DeviceUnavailable(format!("stream {stream}")))
        }
    }

    /// Read back a stream after a write. Between reads it blocks on the
    /// server's change events, so a slow server is waited for, not polled.
    async fn wait_for_stream(
        &self,
        mut events: ChangeEvents,
        stream: u32,
        matches: impl Fn(&AudioStream) -> bool,
    ) -> Result<AudioSnapshot, AudioError> {
        timeout(MUTATION_TIMEOUT, async {
            loop {
                let snapshot = self.snapshot().await?;
                match snapshot.streams.iter().find(|item| item.index == stream) {
                    None => return Err(AudioError::DeviceUnavailable(format!("stream {stream}"))),
                    Some(item) if matches(item) => return Ok(snapshot),
                    Some(_) => events.next_change().await?,
                }
            }
        })
        .await
        .map_err(|_| AudioError::Timeout)?
    }

    async fn set_volume(
        &self,
        direction: AudioDirection,
        device: &str,
        percent: u32,
    ) -> Result<AudioSnapshot, AudioError> {
        if percent > 150 {
            return Err(AudioError::InvalidVolume);
        }
        // ponytail: serialize all audio writes; per-device locks if contention matters.
        let _guard = self.mutation_lock.lock().await;
        self.set_volume_locked(direction, device, percent).await
    }

    async fn set_volume_locked(
        &self,
        direction: AudioDirection,
        device: &str,
        percent: u32,
    ) -> Result<AudioSnapshot, AudioError> {
        self.ensure_device(direction, device).await?;
        let verb = match direction {
            AudioDirection::Output => "set-sink-volume",
            AudioDirection::Input => "set-source-volume",
        };
        let events = ChangeEvents::open(&self.executable)?;
        self.run(&[verb, device, &format!("{percent}%")]).await?;
        self.wait_for(events, direction, device, |snapshot| {
            let devices = match direction {
                AudioDirection::Output => &snapshot.outputs,
                AudioDirection::Input => &snapshot.inputs,
            };
            devices
                .iter()
                .find(|item| item.name == device)
                .is_some_and(|item| {
                    item.volume_millipercent
                        .iter()
                        .all(|volume| volume.abs_diff(percent * 1000) <= 1000)
                })
        })
        .await
    }

    async fn set_mute(
        &self,
        direction: AudioDirection,
        device: &str,
        muted: bool,
    ) -> Result<AudioSnapshot, AudioError> {
        let _guard = self.mutation_lock.lock().await;
        self.set_mute_locked(direction, device, muted).await
    }

    async fn set_mute_locked(
        &self,
        direction: AudioDirection,
        device: &str,
        muted: bool,
    ) -> Result<AudioSnapshot, AudioError> {
        self.ensure_device(direction, device).await?;
        let verb = match direction {
            AudioDirection::Output => "set-sink-mute",
            AudioDirection::Input => "set-source-mute",
        };
        let events = ChangeEvents::open(&self.executable)?;
        self.run(&[verb, device, if muted { "1" } else { "0" }])
            .await?;
        self.wait_for(events, direction, device, |snapshot| {
            let devices = match direction {
                AudioDirection::Output => &snapshot.outputs,
                AudioDirection::Input => &snapshot.inputs,
            };
            devices
                .iter()
                .any(|item| item.name == device && item.muted == muted)
        })
        .await
    }

    async fn set_default(
        &self,
        direction: AudioDirection,
        device: &str,
    ) -> Result<AudioSnapshot, AudioError> {
        let _guard = self.mutation_lock.lock().await;
        self.ensure_device(direction, device).await?;
        let verb = match direction {
            AudioDirection::Output => "set-default-sink",
            AudioDirection::Input => "set-default-source",
        };
        let events = ChangeEvents::open(&self.executable)?;
        self.run(&[verb, device]).await?;
        self.wait_for(events, direction, device, |snapshot| match direction {
            AudioDirection::Output => snapshot.default_output.as_deref() == Some(device),
            AudioDirection::Input => snapshot.default_input.as_deref() == Some(device),
        })
        .await
    }

    async fn ensure_device(
        &self,
        direction: AudioDirection,
        device: &str,
    ) -> Result<(), AudioError> {
        let snapshot = self.snapshot().await?;
        let devices = match direction {
            AudioDirection::Output => &snapshot.outputs,
            AudioDirection::Input => &snapshot.inputs,
        };
        if devices.iter().any(|item| item.name == device) {
            Ok(())
        } else {
            Err(AudioError::DeviceUnavailable(device.to_owned()))
        }
    }

    /// Read a device back after a write. Between reads it blocks on the
    /// server's change events (opened before the write), with the mutation
    /// deadline; a subscription that ends is reported as Disconnected.
    async fn wait_for(
        &self,
        mut events: ChangeEvents,
        direction: AudioDirection,
        device: &str,
        mut matches: impl FnMut(&AudioSnapshot) -> bool,
    ) -> Result<AudioSnapshot, AudioError> {
        timeout(MUTATION_TIMEOUT, async {
            loop {
                let snapshot = self.snapshot().await?;
                let devices = match direction {
                    AudioDirection::Output => &snapshot.outputs,
                    AudioDirection::Input => &snapshot.inputs,
                };
                if !devices.iter().any(|item| item.name == device) {
                    return Err(AudioError::DeviceUnavailable(device.to_owned()));
                }
                if matches(&snapshot) {
                    return Ok(snapshot);
                }
                events.next_change().await?;
            }
        })
        .await
        .map_err(|_| AudioError::Timeout)?
    }

    async fn run(&self, arguments: &[&str]) -> Result<String, AudioError> {
        let output = timeout(
            COMMAND_TIMEOUT,
            Command::new(&self.executable)
                .args(arguments)
                .env("LC_ALL", "C")
                .kill_on_drop(true)
                .stdin(Stdio::null())
                .output(),
        )
        .await
        .map_err(|_| AudioError::Timeout)?
        .map_err(map_io_error)?;
        if output.stdout.len() > MAX_COMMAND_OUTPUT || output.stderr.len() > MAX_COMMAND_OUTPUT {
            return Err(AudioError::InvalidOutput(
                "Pactl output exceeded the size limit".to_owned(),
            ));
        }
        if !output.status.success() {
            let error = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(map_command_error(error));
        }
        String::from_utf8(output.stdout)
            .map_err(|error| AudioError::InvalidOutput(error.to_string()))
    }

    async fn watch_task(&self, sender: mpsc::Sender<Result<AudioSnapshot, AudioError>>) {
        let mut retry_delay = WATCH_RETRY_START;
        // The shell hears about an outage once, not on every failed retry.
        let mut reported_down = false;
        loop {
            if sender.is_closed() {
                return;
            }
            let child_result = Command::new(&self.executable)
                .arg("subscribe")
                .env("LC_ALL", "C")
                .kill_on_drop(true)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            let mut child = match child_result {
                Ok(child) => child,
                Err(error) => {
                    if should_report(reported_down, retry_delay) {
                        reported_down = true;
                        if sender.send(Err(map_io_error(error))).await.is_err() {
                            return;
                        }
                    }
                    if rest(&sender, retry_delay).await {
                        return;
                    }
                    retry_delay = next_retry_delay(retry_delay);
                    continue;
                }
            };
            // Whether this attempt has already told the shell about a failure.
            let mut sent_failure = false;
            let first = self.snapshot().await;
            let report = first.is_ok() || report_failure(reported_down, retry_delay, sent_failure);
            sent_failure |= report && first.is_err();
            reported_down = first.is_err();
            if report && sender.send(first).await.is_err() {
                terminate_child(&mut child).await;
                return;
            }
            let Some(stdout) = child.stdout.take() else {
                let _ = sender.send(Err(AudioError::Disconnected)).await;
                return;
            };
            let mut lines = BufReader::new(stdout).lines();
            loop {
                tokio::select! {
                    _ = sender.closed() => {
                        terminate_child(&mut child).await;
                        return;
                    }
                    line = lines.next_line() => match line {
                        Ok(Some(_)) => {
                            let snapshot = self.snapshot().await;
                            // An event followed by a failed read is the start of
                            // an outage: say so once, and keep the retry delay.
                            let report = snapshot.is_ok()
                                || report_failure(reported_down, retry_delay, sent_failure);
                            sent_failure |= report && snapshot.is_err();
                            if snapshot.is_ok() {
                                retry_delay = WATCH_RETRY_START;
                                sent_failure = false;
                            }
                            reported_down = snapshot.is_err();
                            if report && sender.send(snapshot).await.is_err() {
                                terminate_child(&mut child).await;
                                return;
                            }
                        }
                        Ok(None) => break,
                        Err(_) => break,
                    }
                }
            }
            terminate_child(&mut child).await;
            if report_failure(reported_down, retry_delay, sent_failure) {
                reported_down = true;
                if sender.send(Err(AudioError::Disconnected)).await.is_err() {
                    return;
                }
            }
            if rest(&sender, retry_delay).await {
                return;
            }
            retry_delay = next_retry_delay(retry_delay);
        }
    }
}

/// Wait `delay` before the next reconnect. True if the stream was closed
/// meanwhile, so a shutdown does not wait out a 30-second rest.
async fn rest(sender: &mpsc::Sender<Result<AudioSnapshot, AudioError>>, delay: Duration) -> bool {
    tokio::select! {
        _ = sender.closed() => true,
        _ = tokio::time::sleep(delay) => false,
    }
}

impl Default for AudioClient {
    fn default() -> Self {
        Self::new()
    }
}

/// The server's change events for one write, from `pactl subscribe`.
///
/// Opened before the write is sent, so the write's own change is queued
/// rather than missed. The client name tells the test fixture apart from the
/// long-lived watcher; `pactl` treats it as an ordinary client name.
struct ChangeEvents {
    _child: Child,
    lines: tokio::io::Lines<BufReader<ChildStdout>>,
}

impl ChangeEvents {
    fn open(executable: &Path) -> Result<Self, AudioError> {
        let mut child = Command::new(executable)
            .arg("--client-name=slopos-audio-wait")
            .arg("subscribe")
            .env("LC_ALL", "C")
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(map_io_error)?;
        let stdout = child.stdout.take().ok_or(AudioError::Disconnected)?;
        Ok(Self {
            _child: child,
            lines: BufReader::new(stdout).lines(),
        })
    }

    /// Block until the server reports a change. A subscription that ends,
    /// or whose output cannot be read, is a lost server.
    async fn next_change(&mut self) -> Result<(), AudioError> {
        match self.lines.next_line().await {
            Ok(Some(_)) => Ok(()),
            Ok(None) | Err(_) => Err(AudioError::Disconnected),
        }
    }
}

async fn terminate_child(child: &mut Child) {
    if child.try_wait().ok().flatten().is_none() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

fn map_io_error(error: io::Error) -> AudioError {
    match error.kind() {
        io::ErrorKind::NotFound => AudioError::MissingService("pactl executable not found".into()),
        io::ErrorKind::PermissionDenied => AudioError::PermissionDenied(error.to_string()),
        _ => AudioError::CommandFailed(error.to_string()),
    }
}

fn map_command_error(error: String) -> AudioError {
    let lower = error.to_ascii_lowercase();
    if lower.contains("access denied") || lower.contains("permission denied") {
        AudioError::PermissionDenied(error)
    } else if lower.contains("connection refused") || lower.contains("connection terminated") {
        AudioError::Disconnected
    } else {
        AudioError::CommandFailed(error)
    }
}

/// The longest text kept from a server property, in characters.
const PROPERTY_LIMIT: usize = 120;

/// `pactl --format=json info`. A key that is absent is an error; an empty
/// value means no default device.
#[derive(serde::Deserialize)]
struct JsonInfo {
    default_sink_name: Option<String>,
    default_source_name: Option<String>,
}

fn parse_defaults(info: &str) -> Result<(Option<String>, Option<String>), AudioError> {
    let info: JsonInfo = serde_json::from_str(info).map_err(invalid_json)?;
    let (Some(output), Some(input)) = (info.default_sink_name, info.default_source_name) else {
        return Err(AudioError::InvalidOutput(
            "Pactl info omitted default device fields".to_owned(),
        ));
    };
    Ok((nonempty(&output), nonempty(&input)))
}

fn invalid_json(error: serde_json::Error) -> AudioError {
    AudioError::InvalidOutput(format!("pactl printed invalid JSON: {error}"))
}

fn nonempty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// One channel of a `volume` object. `value_percent` is pactl's own text,
/// such as `"100%"` or `"50.00%"`.
#[derive(serde::Deserialize)]
struct JsonChannel {
    value_percent: String,
}

/// One entry of `pactl --format=json list sinks` or `list sources`.
#[derive(serde::Deserialize)]
struct JsonDevice {
    index: u32,
    name: Option<String>,
    description: Option<String>,
    mute: Option<bool>,
    #[serde(default, deserialize_with = "ordered_channels")]
    volume: Vec<(String, JsonChannel)>,
}

/// Reads a `volume` object as its channels in the order pactl wrote them.
/// A `BTreeMap` would sort them by name and lose that order.
fn ordered_channels<'de, D>(deserializer: D) -> Result<Vec<(String, JsonChannel)>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Channels;
    impl<'de> serde::de::Visitor<'de> for Channels {
        type Value = Vec<(String, JsonChannel)>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a map of channel volumes")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut channels = Vec::new();
            while let Some(entry) = map.next_entry::<String, JsonChannel>()? {
                channels.push(entry);
            }
            Ok(channels)
        }
    }
    deserializer.deserialize_map(Channels)
}

fn parse_devices(output: &str, direction: AudioDirection) -> Result<Vec<AudioDevice>, AudioError> {
    let devices: Vec<JsonDevice> = serde_json::from_str(output).map_err(invalid_json)?;
    let mut result = Vec::with_capacity(devices.len());
    for device in devices {
        let name = device
            .name
            .as_deref()
            .and_then(nonempty)
            .ok_or_else(|| AudioError::InvalidOutput("device omitted name".into()))?;
        if direction == AudioDirection::Input && name.ends_with(".monitor") {
            continue;
        }
        let muted = device
            .mute
            .ok_or_else(|| AudioError::InvalidOutput("device omitted mute state".into()))?;
        result.push(AudioDevice {
            index: device.index,
            name,
            description: device.description.as_deref().and_then(nonempty),
            direction,
            muted,
            volume_millipercent: channel_volumes(&device.volume)?,
            is_default: false,
        });
    }
    Ok(result)
}

/// Every channel's volume in thousandths of a percent, in pactl's order.
fn channel_volumes(channels: &[(String, JsonChannel)]) -> Result<Vec<u32>, AudioError> {
    if channels.is_empty() {
        return Err(AudioError::InvalidOutput(
            "device has no volume channels".into(),
        ));
    }
    channels
        .iter()
        .map(|(_, channel)| parse_millipercent(&channel.value_percent))
        .collect()
}

/// One entry of `pactl --format=json list sink-inputs`: an application stream.
#[derive(serde::Deserialize)]
struct JsonStream {
    index: u32,
    sink: Option<u32>,
    mute: Option<bool>,
    #[serde(default, deserialize_with = "ordered_channels")]
    volume: Vec<(String, JsonChannel)>,
    #[serde(default)]
    properties: BTreeMap<String, serde_json::Value>,
}

fn parse_streams(output: &str) -> Result<Vec<AudioStream>, AudioError> {
    let streams: Vec<JsonStream> = serde_json::from_str(output).map_err(invalid_json)?;
    streams
        .into_iter()
        .map(|stream| {
            let property = |key: &str| {
                stream
                    .properties
                    .get(key)
                    .and_then(serde_json::Value::as_str)
                    .and_then(|value| {
                        nonempty(value).map(|v| v.chars().take(PROPERTY_LIMIT).collect())
                    })
            };
            let application = property("application.name")
                .or_else(|| property("application.process.binary"))
                .unwrap_or_else(|| format!("Stream {}", stream.index));
            Ok(AudioStream {
                index: stream.index,
                application,
                media: property("media.name"),
                output: stream
                    .sink
                    .ok_or_else(|| AudioError::InvalidOutput("stream omitted its sink".into()))?,
                muted: stream
                    .mute
                    .ok_or_else(|| AudioError::InvalidOutput("stream omitted mute state".into()))?,
                volume_millipercent: channel_volumes(&stream.volume)?,
            })
        })
        .collect()
}

fn parse_millipercent(value: &str) -> Result<u32, AudioError> {
    let percent = value
        .trim()
        .strip_suffix('%')
        .ok_or_else(|| AudioError::InvalidOutput("volume omitted percent".into()))?;
    let (whole, fraction) = percent.split_once('.').unwrap_or((percent, ""));
    let whole = whole
        .parse::<u32>()
        .map_err(|error| AudioError::InvalidOutput(format!("invalid volume: {error}")))?;
    if fraction.len() > 3 || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(AudioError::InvalidOutput("invalid volume precision".into()));
    }
    let fraction_value = if fraction.is_empty() {
        0
    } else {
        fraction
            .parse::<u32>()
            .map_err(|error| AudioError::InvalidOutput(format!("invalid volume: {error}")))?
            * 10_u32.pow(3 - fraction.len() as u32)
    };
    whole
        .checked_mul(1000)
        .and_then(|whole| whole.checked_add(fraction_value))
        .ok_or_else(|| AudioError::InvalidOutput("volume overflow".into()))
}

#[cfg(test)]
mod tests {
    use super::{
        next_retry_delay, report_failure, should_report, WATCH_RETRY_MAX, WATCH_RETRY_START,
    };

    #[test]
    fn an_outage_is_reported_once_and_then_again_only_at_the_longest_rest() {
        assert!(should_report(false, WATCH_RETRY_START));
        assert!(!should_report(true, WATCH_RETRY_START));
        assert!(!should_report(true, WATCH_RETRY_MAX / 2));
        assert!(should_report(true, WATCH_RETRY_MAX));
    }

    #[test]
    fn a_failed_read_and_the_end_of_the_subscription_report_one_failure_per_attempt() {
        for delay in [WATCH_RETRY_START, WATCH_RETRY_MAX] {
            // First failure of an attempt: reported (at the start because
            // nothing was reported yet, at the cap because it is the periodic
            // report).
            assert!(report_failure(delay == WATCH_RETRY_MAX, delay, false));
            // Same attempt, second failure: never.
            assert!(!report_failure(true, delay, true));
            assert!(!report_failure(false, delay, true));
        }
        // Below the cap a repeat in a later attempt stays silent.
        assert!(!report_failure(true, WATCH_RETRY_START, false));
    }

    #[tokio::test]
    async fn several_failed_retries_report_one_outage_and_a_later_outage_reports_again() {
        let (client, directory) = fixture_client();
        let down = directory.path().join("server_down");
        std::fs::write(&down, "1").unwrap();
        let mut events = client.watch();
        assert!(matches!(
            next_event(&mut events).await,
            Err(AudioError::Disconnected)
        ));
        // 250 ms, 500 ms and 1 s retries all fail: nothing more is reported.
        assert!(
            timeout(Duration::from_millis(1_700), events.next())
                .await
                .is_err(),
            "a failed retry was reported again"
        );
        std::fs::remove_file(&down).unwrap();
        let recovered = timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(snapshot) = next_event(&mut events).await {
                    return snapshot;
                }
            }
        })
        .await
        .expect("the watcher resumes once the server answers");
        assert_eq!(recovered.availability, Availability::Available);
        // Back up, then down again: a new outage is reported.
        std::fs::write(&down, "1").unwrap();
        timeout(Duration::from_secs(10), async {
            loop {
                if next_event(&mut events).await.is_err() {
                    return;
                }
            }
        })
        .await
        .expect("a second outage is reported");
    }

    #[test]
    fn reconnect_delay_doubles_then_stops_at_the_cap() {
        let mut delay = WATCH_RETRY_START;
        let mut seen = vec![delay];
        for _ in 0..12 {
            delay = next_retry_delay(delay);
            seen.push(delay);
        }
        assert!(seen.windows(2).all(|pair| pair[1] >= pair[0]));
        assert_eq!(delay, WATCH_RETRY_MAX);
        assert_eq!(next_retry_delay(WATCH_RETRY_MAX), WATCH_RETRY_MAX);
    }

    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Write an executable fixture script without ever holding it open for
    /// writing in this process: tests run on parallel threads, and a thread
    /// forking while the descriptor is open would make exec'ing the script
    /// fail with ETXTBSY. A short-lived `cp` does the writing instead.
    fn write_script(path: &std::path::Path, text: &str) {
        let staging = path.with_extension("source");
        std::fs::write(&staging, text).unwrap();
        let status = std::process::Command::new("cp")
            .arg(&staging)
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn fixture_client() -> (AudioClient, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("output_volume"), "85").unwrap();
        std::fs::write(directory.path().join("input_volume"), "60").unwrap();
        std::fs::write(directory.path().join("output_mute"), "0").unwrap();
        std::fs::write(directory.path().join("input_mute"), "0").unwrap();
        std::fs::write(directory.path().join("default_output"), "sink.one").unwrap();
        std::fs::write(directory.path().join("default_input"), "source.one").unwrap();
        std::fs::write(directory.path().join("remove_sink_two"), "0").unwrap();
        std::fs::write(directory.path().join("subscription_attempts"), "0").unwrap();
        std::fs::write(directory.path().join("stream_volume"), "100").unwrap();
        std::fs::write(directory.path().join("stream_mute"), "no").unwrap();
        std::fs::write(directory.path().join("stream_sink"), "1").unwrap();
        std::fs::write(directory.path().join("event_log"), "").unwrap();
        let executable = directory.path().join("pactl");
        write_script(
            &executable,
            r##"#!/bin/sh
set -eu
root=${0%/*}
if [ -f "$root/server_down" ]; then printf 'Connection refused\n' >&2; exit 1; fi
waiter=0
if [ "${1:-}" = --client-name=slopos-audio-wait ]; then shift; waiter=1; fi
if [ "${1:-}" = --format=json ]; then shift; fi
case "$1" in
  set-*|move-*)
    [ ! -f "$root/writes_fail" ] || { printf 'Failure: Access denied\n' >&2; exit 1; }
    [ ! -f "$root/writes_ignored" ] || exit 0 ;;
esac
        case "$1" in
  info)
    printf '{"server_name":"fixture","default_sink_name":"%s","default_source_name":"%s"}\n' "$(cat "$root/default_output")" "$(cat "$root/default_input")"
    ;;
  list)
    if [ "$2" = sink-inputs ]; then
      mute=false; [ "$(cat "$root/stream_mute")" = yes ] && mute=true
      printf '[{"index":42,"sink":%s,"mute":%s,"volume":{"front-left":{"value":65536,"value_percent":"%s%%"},"front-right":{"value":65536,"value_percent":"%s%%"}},"properties":{"media.name":"Playback","application.name":"Fixture Player","application.process.binary":"fixture"}}]\n' "$(cat "$root/stream_sink")" "$mute" "$(cat "$root/stream_volume")" "$(cat "$root/stream_volume")"
    elif [ "$2" = sinks ]; then
      sep=
      printf '['
      for index in 1 2 3 4; do
        case "$index" in 1) name=sink.one ;; 2) name=sink.two ;; 3) name=sink.denied ;; *) name=sink.failed ;; esac
        [ "$name" != sink.two ] || [ "$(cat "$root/remove_sink_two")" != 2 ] || continue
        volume=$(cat "$root/output_volume")
        mute=false
        [ "$(cat "$root/output_mute")" = 1 ] && mute=true
        printf '%s{"index":%s,"name":"%s","description":"Fixture output %s","mute":%s,"volume":{"front-left":{"value":65536,"value_percent":"%s%%"},"front-right":{"value":65536,"value_percent":"%s%%"}}}' "$sep" "$index" "$name" "$index" "$mute" "$volume" "$volume"
        sep=,
      done
      printf ']\n'
    else
      volume=$(cat "$root/input_volume")
      mute=false
      [ "$(cat "$root/input_mute")" = 1 ] && mute=true
      printf '[{"index":0,"name":"sink.one.monitor","description":"Monitor","mute":false,"volume":{"mono":{"value":65536,"value_percent":"100%%"}}}'
      for index in 1 2; do
        name="source.$([ "$index" = 1 ] && printf one || printf two)"
        printf ',{"index":%s,"name":"%s","description":"Fixture input %s","mute":%s,"volume":{"mono":{"value":65536,"value_percent":"%s%%"}}}' "$index" "$name" "$index" "$mute" "$volume"
      done
      printf ']\n'
    fi
    ;;
  set-sink-volume)
    [ "$2" = sink.denied ] && { printf 'Failure: Access denied\n' >&2; exit 1; }
    [ "$2" = sink.failed ] && { printf 'Failure: device failure\n' >&2; exit 1; }
    if [ "$2" = sink.two ] && [ "$(cat "$root/remove_sink_two")" = 1 ]; then
      printf '2\n' > "$root/remove_sink_two"
      exit 0
    fi
    [ "$2" != sink.two ] || [ "$(cat "$root/remove_sink_two")" != 2 ] || exit 1
    printf '%s\n' "${3%%%}" > "$root/output_volume"
    ;;
  set-source-volume) printf '%s\n' "${3%%%}" > "$root/input_volume" ;;
  set-sink-mute)
    [ "$2" = sink.denied ] && { printf 'Failure: Access denied\n' >&2; exit 1; }
    [ "$2" = sink.failed ] && { printf 'Failure: device failure\n' >&2; exit 1; }
    printf '%s\n' "$3" > "$root/output_mute" ;;
  set-source-mute) printf '%s\n' "$3" > "$root/input_mute" ;;
  set-default-sink) printf '%s\n' "$2" > "$root/default_output" ;;
  set-sink-input-volume) [ "$2" = 42 ] || exit 1; printf '%s\n' "${3%%%}" > "$root/stream_volume" ;;
  set-sink-input-mute) [ "$2" = 42 ] || exit 1; [ "$3" = 1 ] && printf yes > "$root/stream_mute" || printf no > "$root/stream_mute" ;;
  move-sink-input) [ "$2" = 42 ] || exit 1; [ "$3" = sink.two ] && printf 2 > "$root/stream_sink" ;;
  set-default-source) printf '%s\n' "$2" > "$root/default_input" ;;
  subscribe)
    # The mutation waiter sees the events of its own write, from the log.
    [ "$waiter" = 0 ] || exec tail -n 0 -F "$root/event_log"
    attempts=$(cat "$root/subscription_attempts")
    printf '%s\n' "$((attempts + 1))" > "$root/subscription_attempts"
    [ "$attempts" != 0 ] || exit 0
    if [ -f "$root/hold_subscription" ]; then
      read -r volume < "$root/events"
      printf '%s\n' "$volume" > "$root/output_volume"
      printf "Event 'change' on sink #1\n"
      exit 0
    fi
    printf '90\n' > "$root/output_volume.$$.tmp"
    mv "$root/output_volume.$$.tmp" "$root/output_volume"
    printf "Event 'change' on sink #1\n"
    ;;
  *) printf 'unexpected command: %s\n' "$*" >&2; exit 2 ;;
esac
# A write that reached this line succeeded: tell the server's subscribers.
case "$1" in set-*|move-*) printf "Event 'change' on sink #1\n" >> "$root/event_log" ;; esac
"##,
        );
        (
            AudioClient {
                executable,
                revision: Arc::new(AtomicU64::new(0)),
                mutation_lock: Arc::new(Mutex::new(())),
            },
            directory,
        )
    }

    #[test]
    fn sink_and_source_output_preserves_device_identity_state_and_channels() {
        let sinks = r#"[{"index":3,"name":"alsa_output.usb-test","description":"USB Speakers","mute":false,"volume":{"front-left":{"value":32768,"value_percent":"50.00%","db":"-18.06 dB"},"front-right":{"value":65536,"value_percent":"100%","db":"0.00 dB"}}}]"#;
        let sources = r#"[{"index":4,"name":"alsa_input.usb-test","description":"USB Microphone","mute":true,"volume":{"mono":{"value":49152,"value_percent":"75%","db":"-7.50 dB"}}}]"#;
        let outputs = parse_devices(sinks, AudioDirection::Output).unwrap();
        let inputs = parse_devices(sources, AudioDirection::Input).unwrap();
        assert_eq!(outputs[0].name, "alsa_output.usb-test");
        assert_eq!(outputs[0].volume_millipercent, [50_000, 100_000]);
        assert!(!outputs[0].muted);
        assert_eq!(inputs[0].volume_millipercent, [75_000]);
        assert!(inputs[0].muted);
    }
    #[test]
    fn empty_devices_and_missing_default_are_not_replaced_with_fixtures() {
        assert!(parse_devices("[]", AudioDirection::Output)
            .unwrap()
            .is_empty());
        assert_eq!(
            parse_defaults(r#"{"default_sink_name":"","default_source_name":""}"#).unwrap(),
            (None, None)
        );
        assert!(matches!(
            parse_defaults(r#"{"default_sink_name":"x"}"#),
            Err(AudioError::InvalidOutput(_))
        ));
    }
    #[test]
    fn malformed_device_state_fails_closed() {
        let bad_mute = r#"[{"index":1,"name":"output","mute":"maybe","volume":{"mono":{"value":65536,"value_percent":"100%"}}}]"#;
        assert!(matches!(
            parse_devices(bad_mute, AudioDirection::Output),
            Err(AudioError::InvalidOutput(_))
        ));
        let no_percent = r#"[{"index":1,"name":"output","mute":false,"volume":{"mono":{"value":65536,"value_percent":"100"}}}]"#;
        assert!(matches!(
            parse_devices(no_percent, AudioDirection::Output),
            Err(AudioError::InvalidOutput(_))
        ));
        assert!(matches!(
            parse_devices("Sink #1\n\tName: output\n", AudioDirection::Output),
            Err(AudioError::InvalidOutput(_))
        ));
    }
    #[test]
    fn monitor_sources_are_not_reported_as_microphone_inputs() {
        let sources = r#"[{"index":0,"name":"alsa_output.test.monitor","mute":false,"volume":{"mono":{"value":65536,"value_percent":"100%"}}},{"index":1,"name":"alsa_input.test","mute":false,"volume":{"mono":{"value":65536,"value_percent":"100%"}}}]"#;
        let inputs = parse_devices(sources, AudioDirection::Input).unwrap();
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].name, "alsa_input.test");
    }
    #[test]
    fn availability_preserves_service_and_permission_states() {
        assert_eq!(
            AudioError::MissingService("pactl".into()).availability(),
            Availability::MissingService
        );
        assert_eq!(
            AudioError::PermissionDenied("denied".into()).availability(),
            Availability::PermissionDenied
        );
    }

    #[tokio::test]
    async fn refused_mute_changes_are_reported_and_leave_the_mute_state_unchanged() {
        let (client, directory) = fixture_client();
        assert!(matches!(
            client.set_output_muted("sink.denied", true).await,
            Err(AudioError::PermissionDenied(_))
        ));
        assert!(matches!(
            client.set_output_muted("sink.failed", true).await,
            Err(AudioError::CommandFailed(_))
        ));
        assert_eq!(
            std::fs::read_to_string(directory.path().join("output_mute"))
                .unwrap()
                .trim(),
            "0"
        );
    }

    #[tokio::test]
    async fn pactl_fixture_exercises_snapshot_controls_readback_and_subscription() {
        let (client, _directory) = fixture_client();
        let initial = client.snapshot().await.unwrap();
        assert_eq!(initial.availability, Availability::Available);
        assert_eq!(initial.default_output.as_deref(), Some("sink.one"));
        assert_eq!(initial.default_input.as_deref(), Some("source.one"));
        assert_eq!(initial.outputs.len(), 4);
        assert_eq!(initial.inputs.len(), 2);
        assert!(!initial
            .inputs
            .iter()
            .any(|device| device.name.ends_with(".monitor")));

        let volume = client.set_output_volume("sink.two", 42).await.unwrap();
        assert_eq!(volume.outputs[1].volume_millipercent, [42_000, 42_000]);
        let muted = client.set_output_muted("sink.two", true).await.unwrap();
        assert!(muted.outputs[1].muted);
        let input_volume = client.set_input_volume("source.two", 33).await.unwrap();
        assert_eq!(input_volume.inputs[1].volume_millipercent, [33_000]);
        let input_muted = client.set_input_muted("source.two", true).await.unwrap();
        assert!(input_muted.inputs[1].muted);
        let default_output = client.set_default_output("sink.two").await.unwrap();
        assert_eq!(default_output.default_output.as_deref(), Some("sink.two"));
        let default_input = client.set_default_input("source.two").await.unwrap();
        assert_eq!(default_input.default_input.as_deref(), Some("source.two"));
        assert!(matches!(
            client.set_output_volume("sink.two", 151).await,
            Err(AudioError::InvalidVolume)
        ));
        assert!(matches!(
            client.set_output_volume("sink.denied", 50).await,
            Err(AudioError::PermissionDenied(_))
        ));
        assert!(matches!(
            client.set_output_volume("sink.failed", 50).await,
            Err(AudioError::CommandFailed(_))
        ));

        let mut events = client.watch();
        let first = timeout(Duration::from_secs(2), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let disconnected = timeout(Duration::from_secs(2), events.next())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(disconnected, Err(AudioError::Disconnected)));
        let mut reconnected = None;
        for _ in 0..3 {
            match timeout(Duration::from_secs(2), events.next())
                .await
                .unwrap()
                .unwrap()
            {
                Ok(snapshot) if snapshot.outputs[0].volume_millipercent == [90_000, 90_000] => {
                    reconnected = Some(snapshot);
                    break;
                }
                Ok(_) | Err(AudioError::Disconnected) => {}
                Err(error) => panic!("unexpected audio watcher failure: {error}"),
            }
        }
        let reconnected =
            reconnected.expect("watcher must reconnect and publish current audio state");
        assert!(reconnected.revision > first.revision);
        events.close().await;
    }

    async fn next_event(events: &mut AudioEventStream) -> Result<AudioSnapshot, AudioError> {
        timeout(Duration::from_secs(5), events.next())
            .await
            .expect("audio watcher went silent")
            .expect("audio watcher stopped")
    }

    #[tokio::test]
    async fn server_that_answers_reads_but_fails_every_write_leaves_state_unchanged() {
        let (client, directory) = fixture_client();
        let before = client.snapshot().await.unwrap();
        std::fs::write(directory.path().join("writes_fail"), "1").unwrap();

        let failures = [
            client.set_output_volume("sink.two", 42).await,
            client.set_output_muted("sink.two", true).await,
            client.set_input_volume("source.two", 33).await,
            client.set_input_muted("source.two", true).await,
            client.set_default_output("sink.two").await,
            client.set_default_input("source.two").await,
            client.adjust_default_output_volume(5).await,
            client.toggle_default_output_mute().await,
            client.set_stream_volume(42, 40).await,
            client.set_stream_muted(42, true).await,
            client.move_stream(42, "sink.two").await,
        ];
        for result in failures {
            let error = result.expect_err("a refused write must not report success");
            assert_eq!(
                error.availability(),
                Availability::PermissionDenied,
                "unexpected write failure: {error}"
            );
        }

        let after = client.snapshot().await.unwrap();
        assert_eq!(after.availability, Availability::Available);
        assert_eq!(after.default_output, before.default_output);
        assert_eq!(after.default_input, before.default_input);
        assert_eq!(after.outputs, before.outputs);
        assert_eq!(after.inputs, before.inputs);
        assert_eq!(after.streams, before.streams);
        assert!(after.revision > before.revision);
    }

    #[tokio::test]
    async fn accepted_write_that_never_reads_back_times_out_instead_of_succeeding() {
        let (client, directory) = fixture_client();
        std::fs::write(directory.path().join("writes_ignored"), "1").unwrap();
        let error = client.set_output_volume("sink.two", 42).await.unwrap_err();
        assert!(matches!(error, AudioError::Timeout), "{error:?}");
        assert_eq!(error.availability(), Availability::Failed);
        let after = client.snapshot().await.unwrap();
        assert_eq!(after.outputs[1].volume_millipercent, [85_000, 85_000]);
    }

    #[tokio::test]
    async fn lost_server_fails_reads_and_writes_then_recovers_without_stale_state() {
        let (client, directory) = fixture_client();
        let before = client.snapshot().await.unwrap();
        let down = directory.path().join("server_down");
        std::fs::write(&down, "1").unwrap();

        let read = client.snapshot().await.unwrap_err();
        assert_eq!(read.availability(), Availability::Disconnected);
        let write = client.set_output_volume("sink.two", 42).await.unwrap_err();
        assert_eq!(write.availability(), Availability::Disconnected);
        let mute = client.toggle_default_output_mute().await.unwrap_err();
        assert_eq!(mute.availability(), Availability::Disconnected);

        std::fs::remove_file(&down).unwrap();
        let after = client.snapshot().await.unwrap();
        assert_eq!(after.availability, Availability::Available);
        assert_eq!(after.outputs, before.outputs);
        let volume = client.set_output_volume("sink.two", 42).await.unwrap();
        assert_eq!(volume.outputs[1].volume_millipercent, [42_000, 42_000]);
    }

    #[tokio::test]
    async fn watch_reports_server_loss_and_resumes_when_the_server_returns() {
        let (client, directory) = fixture_client();
        let down = directory.path().join("server_down");
        std::fs::write(&down, "1").unwrap();
        let mut events = client.watch();
        assert!(matches!(
            next_event(&mut events).await,
            Err(AudioError::Disconnected)
        ));

        std::fs::remove_file(&down).unwrap();
        let recovered = timeout(Duration::from_secs(10), async {
            loop {
                match next_event(&mut events).await {
                    Ok(snapshot) => return snapshot,
                    Err(AudioError::Disconnected) => {}
                    Err(error) => panic!("unexpected audio watcher failure: {error}"),
                }
            }
        })
        .await
        .expect("watcher must resume once the server answers again");
        assert_eq!(recovered.availability, Availability::Available);
        assert_eq!(recovered.default_output.as_deref(), Some("sink.one"));
        drop(events);
    }

    #[tokio::test]
    async fn events_after_a_reconnect_are_delivered_from_the_resumed_subscription() {
        let (client, directory) = fixture_client();
        let pipe = directory.path().join("events");
        let made = std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap();
        assert!(made.success());
        std::fs::write(directory.path().join("hold_subscription"), "1").unwrap();

        let mut events = client.watch();
        let initial = next_event(&mut events).await.unwrap();
        assert_eq!(initial.outputs[0].volume_millipercent, [85_000, 85_000]);
        assert!(matches!(
            next_event(&mut events).await,
            Err(AudioError::Disconnected)
        ));
        let resumed = next_event(&mut events).await.unwrap();
        assert_eq!(resumed.outputs[0].volume_millipercent, [85_000, 85_000]);

        // Opening the pipe for writing waits until the resumed subscription
        // reads it, so the server-side change happens only after the reconnect.
        let writer = pipe.clone();
        timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || std::fs::write(writer, "55\n")),
        )
        .await
        .expect("resumed subscription must read the event pipe")
        .unwrap()
        .unwrap();

        let event = next_event(&mut events).await.unwrap();
        assert_eq!(event.outputs[0].volume_millipercent, [55_000, 55_000]);
        assert!(event.revision > resumed.revision);
        drop(events);
    }

    #[tokio::test]
    async fn application_streams_are_listed_and_controlled() {
        let (client, directory) = fixture_client();
        let snapshot = client.snapshot().await.unwrap();
        assert_eq!(
            snapshot.streams,
            vec![AudioStream {
                index: 42,
                application: "Fixture Player".into(),
                media: Some("Playback".into()),
                output: 1,
                muted: false,
                volume_millipercent: vec![100_000, 100_000],
            }]
        );
        let changed = client.set_stream_volume(42, 40).await.unwrap();
        assert_eq!(changed.streams[0].volume_millipercent, vec![40_000, 40_000]);
        let changed = client.set_stream_muted(42, true).await.unwrap();
        assert!(changed.streams[0].muted);
        let moved = client.move_stream(42, "sink.two").await.unwrap();
        assert_eq!(moved.streams[0].output, 2);
        assert!(matches!(
            client.move_stream(42, "sink.none").await,
            Err(AudioError::DeviceUnavailable(_))
        ));
        assert!(matches!(
            client.set_stream_volume(7, 10).await,
            Err(AudioError::DeviceUnavailable(_))
        ));
        assert!(matches!(
            client.set_stream_volume(42, 151).await,
            Err(AudioError::InvalidVolume)
        ));
        drop(directory);
    }

    #[test]
    fn stream_blocks_without_names_or_with_bad_fields() {
        let channel = r#""volume":{"mono":{"value":65536,"value_percent":"100%"}}"#;
        let unnamed = format!(
            r#"[{{"index":3,"sink":0,"mute":false,{channel},"properties":{{"application.process.binary":"mpv"}}}}]"#
        );
        assert_eq!(parse_streams(&unnamed).unwrap()[0].application, "mpv");
        let bare = format!(r#"[{{"index":4,"sink":0,"mute":false,{channel}}}]"#);
        assert_eq!(parse_streams(&bare).unwrap()[0].application, "Stream 4");
        let no_sink = format!(r#"[{{"index":5,"mute":false,{channel}}}]"#);
        assert!(parse_streams(&no_sink).is_err());
        assert!(parse_streams("Sink Input #x\n").is_err());
        assert!(parse_streams("[]").unwrap().is_empty());
    }
    /// Records copied from `pactl` 16.1 (PulseAudio) output, not written by
    /// hand, so the parsers are checked against what a real server prints.
    #[test]
    fn parses_records_printed_by_pactl_16() {
        let sink = r#"[{"index":0,"state":"IDLE","name":"testsink","description":"Null Output","driver":"module-null-sink.c","sample_specification":"s16le 2ch 44100Hz","channel_map":"front-left,front-right","owner_module":0,"mute":false,"volume":{"front-left":{"value":65536,"value_percent":"100%","db":"0.00 dB"},"front-right":{"value":65536,"value_percent":"100%","db":"0.00 dB"}},"balance":0.00,"base_volume":{"value":65536,"value_percent":"100%","db":"0.00 dB"},"monitor_source":"testsink.monitor","latency":{"actual":1980245.00,"configured":2000000.00},"flags":["DECIBEL_VOLUME","LATENCY","SET_FORMATS"],"properties":{"device.description":"Null Output"},"ports":[],"active_port":null,"formats":["pcm"]}]"#;
        let outputs = parse_devices(sink, AudioDirection::Output).unwrap();
        assert_eq!(outputs[0].name, "testsink");
        assert_eq!(outputs[0].description.as_deref(), Some("Null Output"));
        assert_eq!(outputs[0].volume_millipercent, [100_000, 100_000]);
        assert!(!outputs[0].muted);

        let stream = r#"[{"index":0,"driver":"protocol-native.c","owner_module":"1","client":"5","sink":0,"sample_specification":"s16le 2ch 44100Hz","channel_map":"front-left,front-right","format":"pcm","corked":false,"mute":false,"volume":{"front-left":{"value":65536,"value_percent":"100%","db":"0.00 dB"},"front-right":{"value":65536,"value_percent":"100%","db":"0.00 dB"}},"balance":0.00,"buffer_latency_usec":2000000.00,"sink_latency_usec":1919694.00,"resample_method":"","properties":{"application.name":"slopos-fixture-app","media.name":"Test tone","native-protocol.peer":"UNIX socket client","application.process.id":"1001","application.process.binary":"pacat"}}]"#;
        let streams = parse_streams(stream).unwrap();
        assert_eq!(streams[0].index, 0);
        assert_eq!(streams[0].output, 0);
        assert_eq!(streams[0].application, "slopos-fixture-app");
        assert_eq!(streams[0].media.as_deref(), Some("Test tone"));
        assert_eq!(streams[0].volume_millipercent, [100_000, 100_000]);
    }

    #[tokio::test]
    async fn concurrent_default_volume_adjustments_are_serialized() {
        let (client, _directory) = fixture_client();
        let (first, second) = tokio::join!(
            client.adjust_default_output_volume(5),
            client.adjust_default_output_volume(5)
        );
        let first = first.unwrap();
        let second = second.unwrap();
        assert_eq!(first.outputs[0].volume_millipercent, [90_000, 90_000]);
        assert_eq!(second.outputs[0].volume_millipercent, [95_000, 95_000]);
    }

    #[tokio::test]
    async fn concurrent_default_mute_toggles_are_serialized() {
        let (client, _directory) = fixture_client();
        let (first, second) = tokio::join!(
            client.toggle_default_output_mute(),
            client.toggle_default_output_mute()
        );
        assert!(first.unwrap().outputs[0].muted);
        assert!(!second.unwrap().outputs[0].muted);
    }

    #[tokio::test]
    async fn mutation_reports_target_removed_during_readback() {
        let (client, directory) = fixture_client();
        std::fs::write(directory.path().join("remove_sink_two"), "1").unwrap();
        assert!(matches!(
            client.set_output_volume("sink.two", 42).await,
            Err(AudioError::DeviceUnavailable(name)) if name == "sink.two"
        ));
    }

    #[tokio::test]
    async fn connect_fails_when_pactl_cannot_print_json() {
        // A pactl that accepts plain `info` but not `--format=json` must not
        // connect: the first snapshot would fail on a connection that looked fine.
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("pactl");
        write_script(
            &executable,
            "#!/bin/sh\nif [ \"${1:-}\" = --format=json ]; then echo 'unknown option' >&2; exit 2; fi\nexit 0\n",
        );
        let client = AudioClient {
            executable,
            revision: Arc::new(AtomicU64::new(0)),
            mutation_lock: Arc::new(Mutex::new(())),
        };
        assert!(AudioClient::connect_with(client).await.is_err());
    }

    #[test]
    fn channels_keep_the_order_pactl_wrote_them() {
        // Non-alphabetical names with unequal levels: sorted order would give 50, 100.
        let json = r#"[{"index":1,"name":"sink.one","description":"d","mute":false,
            "volume":{"front-right":{"value":32768,"value_percent":"50%"},
                      "front-left":{"value":65536,"value_percent":"100%"}}}]"#;
        let devices = parse_devices(json, AudioDirection::Output).unwrap();
        assert_eq!(devices[0].volume_millipercent, vec![50_000, 100_000]);
    }

    #[tokio::test]
    async fn missing_pactl_is_reported_without_fabricating_audio_state() {
        let client = AudioClient {
            executable: PathBuf::from("/no/such/pactl"),
            revision: Arc::new(AtomicU64::new(0)),
            mutation_lock: Arc::new(Mutex::new(())),
        };
        let error = client.snapshot().await.unwrap_err();
        assert_eq!(error.availability(), Availability::MissingService);
    }

    #[tokio::test]
    async fn pactl_command_timeout_kills_the_child_process() {
        let directory = tempfile::tempdir().unwrap();
        let pid_file = directory.path().join("child.pid");
        let executable = directory.path().join("pactl");
        write_script(
            &executable,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nexec sleep 30\n",
                pid_file.display()
            ),
        );
        let client = AudioClient {
            executable,
            revision: Arc::new(AtomicU64::new(0)),
            mutation_lock: Arc::new(Mutex::new(())),
        };

        let result = client.run(&[]).await;
        assert!(
            matches!(result, Err(AudioError::Timeout)),
            "unexpected timed-out command result: {result:?}"
        );
        let child_pid = std::fs::read_to_string(pid_file).unwrap();
        timeout(Duration::from_secs(1), async {
            loop {
                match std::fs::read_to_string(format!("/proc/{}/stat", child_pid.trim())) {
                    Ok(stat) => {
                        let state = stat
                            .rsplit_once(')')
                            .unwrap()
                            .1
                            .split_whitespace()
                            .next()
                            .unwrap();
                        if state == "Z" {
                            break;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                    Err(error) => panic!("could not inspect timed-out child: {error}"),
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed-out pactl child must stop running");
    }

    #[tokio::test]
    #[ignore = "requires a Pulse-compatible server, slopos_test_null sink, and remapped source"]
    async fn live_pulse_server_round_trips_only_the_named_null_sink() {
        let client = AudioClient::new();
        let initial = client.snapshot().await.unwrap();
        assert_eq!(initial.availability, Availability::Available);
        assert_eq!(initial.default_output.as_deref(), Some("slopos_test_null"));
        assert_eq!(initial.default_input.as_deref(), Some("slopos_test_input"));

        let volume = client
            .set_output_volume("slopos_test_null", 37)
            .await
            .unwrap();
        assert!(volume.outputs.iter().any(|output| {
            output.name == "slopos_test_null"
                && output
                    .volume_millipercent
                    .iter()
                    .all(|value| value.abs_diff(37_000) <= 1_000)
        }));

        let muted = client
            .set_output_muted("slopos_test_null", true)
            .await
            .unwrap();
        assert!(muted
            .outputs
            .iter()
            .any(|output| output.name == "slopos_test_null" && output.muted));
        let unmuted = client
            .set_output_muted("slopos_test_null", false)
            .await
            .unwrap();
        assert!(unmuted
            .outputs
            .iter()
            .any(|output| output.name == "slopos_test_null" && !output.muted));

        let input_volume = client
            .set_input_volume("slopos_test_input", 31)
            .await
            .unwrap();
        assert!(input_volume.inputs.iter().any(|input| {
            input.name == "slopos_test_input"
                && input
                    .volume_millipercent
                    .iter()
                    .all(|value| value.abs_diff(31_000) <= 1_000)
        }));
        let input_muted = client
            .set_input_muted("slopos_test_input", true)
            .await
            .unwrap();
        assert!(input_muted
            .inputs
            .iter()
            .any(|input| input.name == "slopos_test_input" && input.muted));
        let input_unmuted = client
            .set_input_muted("slopos_test_input", false)
            .await
            .unwrap();
        assert!(input_unmuted
            .inputs
            .iter()
            .any(|input| input.name == "slopos_test_input" && !input.muted));
    }
}
