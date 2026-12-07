//! Removable storage devices: list, mount, unmount and eject (P1 item 6).
//!
//! The list and the three actions come from UDisks2 through
//! `slopos_services::storage`, on one worker thread that blocks on the bus
//! (the UDisks2 signal stream and the command queue) and wakes the window when
//! it has something to say. Nothing is polled. When UDisks2 is not there the
//! worker reports it, and the sidebar falls back to the mounted volumes read
//! from the kernel's mount table (`volumes.rs`), which can be opened but not
//! unmounted or ejected from here.
//!
//! [`devices_from`] is the pure part: it decides which blocks of a snapshot
//! are removable filesystems a person can act on.
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;

use slopos_core::ipc::IpcObjectPath;
use slopos_services::storage::{StorageClient, StorageEvent, StorageSnapshot};
use tokio::sync::mpsc as async_mpsc;

use crate::worker::{self, WakeSlot};

/// A removable filesystem UDisks2 knows about, mounted or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub block: IpcObjectPath,
    pub drive: Option<IpcObjectPath>,
    /// What the sidebar shows: the filesystem label, else the drive model,
    /// else the device node's name.
    pub label: String,
    pub fs_type: String,
    /// Where it is mounted, if it is.
    pub mount: Option<PathBuf>,
    /// The drive can be ejected (not every removable drive can).
    pub ejectable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Mount,
    Unmount,
    Eject,
}

impl Action {
    pub fn verb(self) -> &'static str {
        match self {
            Self::Mount => "mount",
            Self::Unmount => "unmount",
            Self::Eject => "eject",
        }
    }
}

/// What the worker tells the window.
#[derive(Debug)]
pub enum Answer {
    /// The current device list, or why it can't be had.
    Devices(Result<Vec<Device>, String>),
    /// An action finished. `Mount` carries the mount point it was given.
    Done {
        action: Action,
        label: String,
        result: Result<Option<PathBuf>, String>,
    },
}

/// The removable filesystems in `snapshot`: blocks that hold a filesystem, are
/// not hidden or system devices, and belong to a removable drive. Sorted by
/// label so the sidebar does not reshuffle between snapshots.
pub fn devices_from(snapshot: &StorageSnapshot) -> Vec<Device> {
    let mut devices: Vec<Device> = snapshot
        .blocks
        .iter()
        .filter_map(|block| {
            let filesystem = block.filesystem.as_ref()?;
            if block.usage.as_deref() != Some("filesystem")
                || block.hint_ignore
                || block.hint_system
            {
                return None;
            }
            let drive = block
                .drive_path
                .as_ref()
                .and_then(|path| snapshot.drives.iter().find(|drive| &drive.path == path))?;
            if !(drive.removable || drive.media_removable) {
                return None;
            }
            let label = block
                .label
                .clone()
                .filter(|label| !label.is_empty())
                .or_else(|| drive.model.clone().filter(|model| !model.is_empty()))
                .or_else(|| {
                    block
                        .device
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .unwrap_or_else(|| "Removable volume".into());
            Some(Device {
                block: block.path.clone(),
                drive: Some(drive.path.clone()),
                label,
                fs_type: block.filesystem_type.clone().unwrap_or_default(),
                mount: filesystem.mount_points.first().cloned(),
                ejectable: drive.ejectable,
            })
        })
        .collect();
    devices.sort_by(|a, b| a.label.cmp(&b.label).then(a.block.cmp(&b.block)));
    devices
}

/// The worker's handle: queue an action, read answers from `results`.
pub struct Service {
    commands: async_mpsc::UnboundedSender<(Action, Device)>,
    pub results: mpsc::Receiver<Answer>,
}

impl Service {
    /// Start the worker. It connects to UDisks2 itself, so a missing service
    /// is reported as an [`Answer::Devices`] error, not a failure here.
    pub fn spawn(slot: WakeSlot) -> std::io::Result<Self> {
        let (commands, command_queue) = async_mpsc::unbounded_channel();
        let (answers, results) = mpsc::channel();
        thread::Builder::new()
            .name("files-devices".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = answers.send(Answer::Devices(Err(error.to_string())));
                        worker::wake(&slot);
                        return;
                    }
                };
                runtime.block_on(serve(command_queue, answers, slot));
            })?;
        Ok(Self { commands, results })
    }

    /// A service with no worker, for tests: answers are pushed by the test and
    /// the queued actions are read back.
    #[cfg(test)]
    pub fn for_test() -> (
        Self,
        mpsc::Sender<Answer>,
        async_mpsc::UnboundedReceiver<(Action, Device)>,
    ) {
        let (commands, queued) = async_mpsc::unbounded_channel();
        let (answers, results) = mpsc::channel();
        (Self { commands, results }, answers, queued)
    }

    /// Queue `action` on `device`. False when the worker has stopped.
    pub fn request(&self, action: Action, device: Device) -> bool {
        self.commands.send((action, device)).is_ok()
    }
}

async fn serve(
    mut commands: async_mpsc::UnboundedReceiver<(Action, Device)>,
    answers: mpsc::Sender<Answer>,
    slot: WakeSlot,
) {
    let say = |answer: Answer| {
        let sent = answers.send(answer).is_ok();
        worker::wake(&slot);
        sent
    };
    let client = match StorageClient::connect().await {
        Ok(client) => client,
        Err(error) => {
            say(Answer::Devices(Err(error.to_string())));
            return;
        }
    };
    let mut events = client.watch();
    loop {
        tokio::select! {
            event = events.next() => {
                let answer = match event {
                    Some(StorageEvent::Snapshot(snapshot)) => Ok(devices_from(&snapshot)),
                    Some(StorageEvent::Unavailable { error, .. }) => Err(error.to_string()),
                    None => {
                        say(Answer::Devices(Err("the UDisks2 watch stopped".into())));
                        return;
                    }
                };
                if !say(Answer::Devices(answer)) {
                    return;
                }
            }
            command = commands.recv() => {
                // The window is gone: stop.
                let Some((action, device)) = command else { return };
                let client = client.clone();
                let answers = answers.clone();
                let slot = slot.clone();
                // Each action runs on its own task so a slow unmount does not
                // stop the device list from updating.
                tokio::spawn(async move {
                    let result = match action {
                        Action::Mount => client.mount(&device.block).await.map(Some),
                        Action::Unmount => client.unmount(&device.block).await.map(|()| None),
                        Action::Eject => match &device.drive {
                            Some(drive) => client.eject(drive).await.map(|()| None),
                            None => {
                                let _ = answers.send(Answer::Done {
                                    action,
                                    label: device.label,
                                    result: Err("this device has no drive to eject".into()),
                                });
                                worker::wake(&slot);
                                return;
                            }
                        },
                    };
                    let _ = answers.send(Answer::Done {
                        action,
                        label: device.label,
                        result: result.map_err(|error| error.to_string()),
                    });
                    worker::wake(&slot);
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slopos_core::capability::Availability;
    use slopos_services::storage::{StorageBlock, StorageDrive, StorageFilesystem};

    fn path(text: &str) -> IpcObjectPath {
        IpcObjectPath::new(text).unwrap()
    }

    fn drive(name: &str, removable: bool, ejectable: bool) -> StorageDrive {
        StorageDrive {
            path: path(&format!("/org/freedesktop/UDisks2/drives/{name}")),
            id: None,
            vendor: None,
            model: Some(format!("{name} model")),
            size: 1 << 30,
            media_available: true,
            media_removable: removable,
            removable,
            ejectable,
            can_power_off: false,
        }
    }

    fn block(name: &str, drive: Option<&str>, label: Option<&str>) -> StorageBlock {
        StorageBlock {
            path: path(&format!("/org/freedesktop/UDisks2/block_devices/{name}")),
            id: None,
            device: PathBuf::from(format!("/dev/{name}")),
            preferred_device: PathBuf::from(format!("/dev/{name}")),
            size: 1 << 30,
            label: label.map(str::to_owned),
            filesystem_type: Some("vfat".into()),
            uuid: None,
            usage: Some("filesystem".into()),
            hint_ignore: false,
            hint_system: false,
            drive_path: drive.map(|d| path(&format!("/org/freedesktop/UDisks2/drives/{d}"))),
            filesystem: Some(StorageFilesystem {
                mount_points: Vec::new(),
            }),
        }
    }

    fn snapshot(blocks: Vec<StorageBlock>, drives: Vec<StorageDrive>) -> StorageSnapshot {
        StorageSnapshot {
            revision: 1,
            availability: Availability::Available,
            blocks,
            drives,
        }
    }

    #[test]
    fn only_removable_filesystems_are_listed() {
        let mut hidden = block("sdb2", Some("usb"), Some("Hidden"));
        hidden.hint_ignore = true;
        let mut system = block("sdb3", Some("usb"), Some("System"));
        system.hint_system = true;
        let mut swap = block("sdb4", Some("usb"), Some("Swap"));
        swap.usage = Some("other".into());
        let mut no_filesystem = block("sdb5", Some("usb"), Some("Raw"));
        no_filesystem.filesystem = None;
        let list = devices_from(&snapshot(
            vec![
                block("sdb1", Some("usb"), Some("Photos")),
                block("sda1", Some("disk"), Some("Internal")),
                block("loop0", None, Some("Loop")),
                hidden,
                system,
                swap,
                no_filesystem,
            ],
            vec![drive("usb", true, true), drive("disk", false, false)],
        ));
        let labels: Vec<&str> = list.iter().map(|d| d.label.as_str()).collect();
        assert_eq!(labels, ["Photos"], "only the removable drive's filesystem");
        assert!(list[0].ejectable);
        assert_eq!(list[0].mount, None);
    }

    #[test]
    fn a_mounted_device_carries_its_mount_point_and_a_missing_label_falls_back() {
        let mut mounted = block("sdb1", Some("usb"), None);
        mounted.filesystem = Some(StorageFilesystem {
            mount_points: vec![PathBuf::from("/run/media/u/USB")],
        });
        let unlabeled_no_model = {
            let mut drive = drive("cd", true, false);
            drive.model = None;
            drive
        };
        let list = devices_from(&snapshot(
            vec![mounted, block("sr0", Some("cd"), Some(""))],
            vec![drive("usb", true, true), unlabeled_no_model],
        ));
        assert_eq!(list.len(), 2);
        let usb = list
            .iter()
            .find(|d| d.fs_type == "vfat" && d.mount.is_some());
        assert_eq!(usb.unwrap().label, "usb model", "the drive model names it");
        assert_eq!(usb.unwrap().mount, Some(PathBuf::from("/run/media/u/USB")));
        let cd = list.iter().find(|d| d.mount.is_none()).unwrap();
        assert_eq!(cd.label, "sr0", "the device node names it last");
        assert!(!cd.ejectable);
    }

    #[test]
    fn the_list_is_sorted_by_label() {
        let list = devices_from(&snapshot(
            vec![
                block("sdc1", Some("usb"), Some("Zed")),
                block("sdb1", Some("usb"), Some("Alpha")),
            ],
            vec![drive("usb", true, true)],
        ));
        let labels: Vec<&str> = list.iter().map(|d| d.label.as_str()).collect();
        assert_eq!(labels, ["Alpha", "Zed"]);
    }

    #[test]
    fn a_test_service_queues_actions_and_delivers_answers() {
        let (service, answers, mut queued) = Service::for_test();
        let device = devices_from(&snapshot(
            vec![block("sdb1", Some("usb"), Some("Photos"))],
            vec![drive("usb", true, true)],
        ))
        .remove(0);
        assert!(service.request(Action::Eject, device.clone()));
        assert_eq!(queued.try_recv().unwrap(), (Action::Eject, device));
        answers.send(Answer::Devices(Ok(Vec::new()))).unwrap();
        assert!(matches!(
            service.results.try_recv(),
            Ok(Answer::Devices(Ok(_)))
        ));
    }
}
