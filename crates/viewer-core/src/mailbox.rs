//! Latest-frame mailbox between the decoder thread and the presenter.
//!
//! A bounded queue that drops the *newest* frame when full (the previous `try_send` behaviour)
//! keeps stale frames on screen and adds a frame of latency per queued entry. For display only
//! the newest decoded frame matters: publishing replaces whatever has not been presented yet.
//! Decoded frames are not reference frames, so dropping them never corrupts decoding.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use tokio::sync::Notify;

struct Inner<T> {
    state: Mutex<State<T>>,
    cv: Condvar,
    notify: Notify,
    replaced: AtomicU64,
}

struct State<T> {
    slot: Option<T>,
    closed: bool,
}

/// Producer side; closing (or dropping the last sender) wakes the receiver with `None`.
pub struct MailboxSender<T> {
    inner: Arc<Inner<T>>,
}

pub struct MailboxReceiver<T> {
    inner: Arc<Inner<T>>,
}

pub fn mailbox<T>() -> (MailboxSender<T>, MailboxReceiver<T>) {
    let inner = Arc::new(Inner {
        state: Mutex::new(State {
            slot: None,
            closed: false,
        }),
        cv: Condvar::new(),
        notify: Notify::new(),
        replaced: AtomicU64::new(0),
    });
    (
        MailboxSender {
            inner: inner.clone(),
        },
        MailboxReceiver { inner },
    )
}

impl<T> MailboxSender<T> {
    /// Stores `value`, replacing an unconsumed one. Returns true if a value was replaced.
    pub fn publish(&self, value: T) -> bool {
        let prev = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.slot.replace(value)
        };
        let replaced = prev.is_some();
        drop(prev);
        if replaced {
            self.inner.replaced.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.cv.notify_one();
        self.inner.notify.notify_one();
        replaced
    }

    fn close(&self) {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closed = true;
        self.inner.cv.notify_all();
        self.inner.notify.notify_one();
    }
}

impl<T> Drop for MailboxSender<T> {
    fn drop(&mut self) {
        self.close();
    }
}

impl<T> MailboxReceiver<T> {
    /// Blocks until a value is available (returns the newest) or the sender is gone.
    pub fn blocking_recv(&mut self) -> Option<T> {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(v) = st.slot.take() {
                return Some(v);
            }
            if st.closed {
                return None;
            }
            st = self.inner.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Async variant of [`blocking_recv`](Self::blocking_recv).
    pub async fn recv(&mut self) -> Option<T> {
        loop {
            {
                let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(v) = st.slot.take() {
                    return Some(v);
                }
                if st.closed {
                    return None;
                }
            }
            self.inner.notify.notified().await;
        }
    }

    /// Frames overwritten before the presenter took them (presenter slower than the decoder).
    pub fn replaced_count(&self) -> u64 {
        self.inner.replaced.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presenter_always_gets_the_newest_frame() {
        let (tx, mut rx) = mailbox::<u32>();
        assert!(!tx.publish(1));
        assert!(tx.publish(2));
        assert!(tx.publish(3));
        assert_eq!(
            rx.blocking_recv(),
            Some(3),
            "stale frames 1 and 2 are skipped"
        );
        assert_eq!(rx.replaced_count(), 2);
        tx.publish(4);
        assert_eq!(rx.blocking_recv(), Some(4));
        drop(tx);
        assert_eq!(rx.blocking_recv(), None);
    }

    #[test]
    fn blocking_receiver_wakes_on_publish_and_close() {
        let (tx, mut rx) = mailbox::<u32>();
        let h = std::thread::spawn(move || {
            let a = rx.blocking_recv();
            let b = rx.blocking_recv();
            (a, b)
        });
        std::thread::sleep(std::time::Duration::from_millis(20));
        tx.publish(7);
        std::thread::sleep(std::time::Duration::from_millis(20));
        drop(tx);
        assert_eq!(h.join().unwrap(), (Some(7), None));
    }

    #[tokio::test]
    async fn async_receiver_wakes_on_publish() {
        let (tx, mut rx) = mailbox::<u32>();
        let t = tokio::spawn(async move { rx.recv().await });
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        tx.publish(9);
        assert_eq!(t.await.unwrap(), Some(9));
    }
}
