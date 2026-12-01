use std::sync::mpsc::{self, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::time::{Duration, Instant};

/// Queues a flush after pending writes and waits for its acknowledgment.
/// Waiting for room in the queue counts against the same timeout.
pub(super) fn queue<T>(
    writer: &SyncSender<T>,
    flush: impl FnOnce(Sender<()>) -> T,
    timeout: Duration,
) -> Result<(), RecvTimeoutError> {
    let started = Instant::now();
    let (done, finished) = mpsc::channel();
    let mut job = flush(done);
    loop {
        match writer.try_send(job) {
            Ok(()) => return finished.recv_timeout(timeout.saturating_sub(started.elapsed())),
            Err(TrySendError::Disconnected(_)) => return Err(RecvTimeoutError::Disconnected),
            Err(TrySendError::Full(pending)) => job = pending,
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(RecvTimeoutError::Timeout);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(5)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flush_waits_for_queued_writes() {
        let (writer, jobs) = mpsc::sync_channel(1);
        writer.try_send(None).unwrap();
        let flush = std::thread::spawn(move || queue(&writer, Some, Duration::from_secs(2)));

        assert!(jobs.recv_timeout(Duration::from_secs(2)).unwrap().is_none());
        jobs.recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap()
            .send(())
            .unwrap();
        assert_eq!(flush.join().unwrap(), Ok(()));
    }

    #[test]
    fn flush_times_out_when_the_queue_stays_full() {
        let (writer, jobs) = mpsc::sync_channel(1);
        writer.try_send(None).unwrap();
        let (result, finished) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = result.send(queue(&writer, Some, Duration::from_millis(25)));
        });

        assert_eq!(
            finished.recv_timeout(Duration::from_secs(2)).unwrap(),
            Err(RecvTimeoutError::Timeout)
        );
        assert!(jobs.try_recv().unwrap().is_none());
    }

    #[test]
    fn flush_times_out_when_the_writer_does_not_acknowledge() {
        let (writer, jobs) = mpsc::sync_channel(1);
        let (result, finished) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = result.send(queue(
                &writer,
                std::convert::identity,
                Duration::from_millis(25),
            ));
        });

        let _acknowledgment = jobs.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            finished.recv_timeout(Duration::from_secs(2)).unwrap(),
            Err(RecvTimeoutError::Timeout)
        );
    }
}
