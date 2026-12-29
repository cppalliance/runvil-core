//! Reuse one upload allocation per endpoint, independently of shared quotas.

use std::mem;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use bytes::Bytes;
use runvil_types::Error;
use tokio::runtime::Handle;
use tokio::time::{Instant, sleep_until};

const IDLE_TIME: Duration = Duration::from_secs(30);

#[derive(Clone, Default)]
pub(super) struct RequestBuffers(Arc<Mutex<Slot>>);

#[derive(Default)]
struct Slot {
    bytes: Vec<u8>,
    // One timer stays armed across checkouts. Each return moves its deadline.
    deadline: Option<Instant>,
}

impl RequestBuffers {
    pub(super) fn encode(
        &self,
        write: impl FnOnce(&mut Vec<u8>) -> Result<(), Error>,
    ) -> Result<Bytes, Error> {
        let (mut bytes, deadline) = {
            let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            (mem::take(&mut slot.bytes), slot.deadline)
        };
        // A busy executor may not have polled the timer yet.
        if deadline.is_some_and(|until| until <= Instant::now()) {
            bytes = Vec::new();
        }
        let mut upload = Upload {
            bytes,
            slot: Arc::downgrade(&self.0),
        };
        write(&mut upload.bytes)?;
        Ok(Bytes::from_owner(upload))
    }

    #[cfg(test)]
    pub(super) fn idle_capacity(&self) -> usize {
        self.0.lock().unwrap().bytes.capacity()
    }
}

// The encoder owns this guard on failure. On success the last Bytes clone
// releases it, even when the transport outlives a cancelled request.
struct Upload {
    bytes: Vec<u8>,
    slot: Weak<Mutex<Slot>>,
}

impl AsRef<[u8]> for Upload {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        if self.bytes.capacity() == 0 {
            return;
        }
        let (Some(slot), Ok(runtime)) = (self.slot.upgrade(), Handle::try_current()) else {
            return;
        };
        self.bytes.clear();
        let deadline = {
            let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
            // The displaced allocation is freed after releasing the lock.
            mem::swap(&mut slot.bytes, &mut self.bytes);
            let deadline = Instant::now() + IDLE_TIME;
            if slot.deadline.replace(deadline).is_some() {
                return;
            }
            deadline
        };
        let expiry = Expiry(self.slot.clone());
        runtime.spawn(expiry.run(deadline));
    }
}

// Construct before spawning so runtime shutdown also frees the allocation
// when the task is cancelled before its first poll.
struct Expiry(Weak<Mutex<Slot>>);

impl Expiry {
    async fn run(mut self, mut deadline: Instant) {
        loop {
            sleep_until(deadline).await;
            let Some(slot) = self.0.upgrade() else {
                return;
            };
            let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(next) = slot.deadline.filter(|&next| next > Instant::now()) {
                deadline = next;
                continue;
            }
            // Disarm cancellation cleanup before another return can rearm.
            self.0 = Weak::new();
            let expired = mem::take(&mut *slot);
            drop(slot);
            drop(expired);
            return;
        }
    }
}

impl Drop for Expiry {
    fn drop(&mut self) {
        if let Some(slot) = self.0.upgrade() {
            let expired = mem::take(&mut *slot.lock().unwrap_or_else(PoisonError::into_inner));
            drop(expired);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::task::yield_now;
    use tokio::time::advance;

    fn body(buffers: &RequestBuffers) -> Bytes {
        buffers
            .encode(|out| {
                assert!(out.is_empty());
                out.extend_from_slice(b"short");
                Ok(())
            })
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn failed_encode_is_cleared_and_the_last_return_restarts_active_expiry() {
        let buffers = RequestBuffers::default();
        let failed = buffers.encode(|out| {
            out.extend_from_slice(b"abandoned partial body");
            Err(Error::malformed("test encode failure"))
        });
        assert!(failed.is_err());
        let capacity = buffers.idle_capacity();
        assert!(capacity >= b"abandoned partial body".len());
        yield_now().await;
        advance(Duration::from_secs(20)).await;
        let short = body(&buffers);
        assert_eq!(short.as_ref(), b"short");
        drop(short);
        advance(Duration::from_secs(10)).await;
        yield_now().await;
        assert_eq!(buffers.idle_capacity(), capacity);
        advance(Duration::from_secs(19)).await;
        assert_eq!(buffers.idle_capacity(), capacity);
        advance(Duration::from_secs(1)).await;
        yield_now().await;
        assert_eq!(buffers.idle_capacity(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn outstanding_upload_and_timer_do_not_keep_the_client_alive() {
        let buffers = RequestBuffers::default();
        let slot = Arc::downgrade(&buffers.0);
        let upload = body(&buffers);
        drop(body(&buffers));
        assert!(buffers.idle_capacity() > 0);
        drop(buffers);
        assert!(slot.upgrade().is_none());
        assert_eq!(upload.as_ref(), b"short");
    }

    #[test]
    fn missing_or_stopped_runtime_releases_the_allocation() {
        let buffers = RequestBuffers::default();
        drop(body(&buffers));
        assert_eq!(buffers.idle_capacity(), 0);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        {
            let _entered = runtime.enter();
            drop(body(&buffers));
            assert!(buffers.idle_capacity() > 0);
        }
        drop(runtime);
        assert_eq!(buffers.idle_capacity(), 0);
    }
}
