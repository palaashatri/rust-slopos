//! Waking a surface from another thread, and passing it the newest value.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};

use slopos_ui::platform::Proxy;

/// Where a surface leaves its wake-up handle once its window exists. Threads
/// may hold the slot from the start; until it is filled, waking does nothing,
/// and the toolkit wakes every new window once so that nothing is missed.
#[derive(Clone, Default)]
pub struct WakeSlot(Arc<Mutex<Option<Proxy>>>);

impl WakeSlot {
    pub fn fill(&self, proxy: Proxy) {
        *lock(&self.0) = Some(proxy);
    }

    pub fn wake(&self) {
        if let Some(proxy) = lock(&self.0).as_ref() {
            proxy.wake();
        }
    }
}

/// One source, any number of listeners. A listener that joins late gets the
/// current value at once, so a Dock that was restarted knows the open windows
/// without waiting for the next change.
#[derive(Clone)]
pub struct Topic<T>(Arc<Mutex<State<T>>>);

struct State<T> {
    latest: Option<T>,
    listeners: Vec<(Sender<T>, WakeSlot)>,
}

impl<T: Clone + PartialEq> Topic<T> {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(State {
            latest: None,
            listeners: Vec::new(),
        })))
    }

    pub fn subscribe(&self, slot: WakeSlot) -> Receiver<T> {
        let (sender, receiver) = mpsc::channel();
        let mut state = lock(&self.0);
        if let Some(latest) = &state.latest {
            let _ = sender.send(latest.clone());
        }
        state.listeners.push((sender, slot));
        receiver
    }

    /// Tell every listener about `value`, unless it is what they already have.
    /// Listeners that are gone are forgotten.
    pub fn publish(&self, value: T) {
        let mut state = lock(&self.0);
        if state.latest.as_ref() == Some(&value) {
            return;
        }
        state.listeners.retain(|(sender, slot)| {
            let heard = sender.send(value.clone()).is_ok();
            if heard {
                slot.wake();
            }
            heard
        });
        state.latest = Some(value);
    }
}

/// A surface that panicked must not take the other one's data with it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listeners_hear_each_change_once_and_a_late_one_gets_the_current_value() {
        let topic = Topic::new();
        let early = topic.subscribe(WakeSlot::default());
        topic.publish(1);
        topic.publish(1);
        topic.publish(2);
        assert_eq!(early.try_iter().collect::<Vec<_>>(), [1, 2]);
        let late = topic.subscribe(WakeSlot::default());
        assert_eq!(late.try_iter().collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn a_listener_that_is_gone_is_forgotten() {
        let topic = Topic::new();
        drop(topic.subscribe(WakeSlot::default()));
        let kept = topic.subscribe(WakeSlot::default());
        topic.publish("windows");
        assert_eq!(lock(&topic.0).listeners.len(), 1);
        assert_eq!(kept.try_recv(), Ok("windows"));
    }
}
