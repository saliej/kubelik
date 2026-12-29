//! Waiting for points in time.

use std::io;
use std::os::fd::OwnedFd;

use rustix::io::Errno;
use rustix::time::{
    Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec, timerfd_create,
    timerfd_settime,
};
use time::OffsetDateTime;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;

/// Wait for a time on the clock of the system.
///
/// Usual timers measure a duration and stand still while the computer sleeps, so that CronJobs
/// would start late afterwards. This can return early if somebody changes the clock.
pub(super) async fn sleep_until(time: OffsetDateTime) -> io::Result<()> {
    let flags = TimerfdFlags::NONBLOCK | TimerfdFlags::CLOEXEC;
    let timer = timerfd_create(TimerfdClockId::Realtime, flags)?;
    // SAFETY: an `OwnedFd` keeps the same open file until it is dropped.
    #[allow(unsafe_code)]
    let timer = unsafe { AsyncFd::register_with_interest(timer, Interest::READABLE) }?;
    let zero = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let value = Timespec {
        tv_sec: time.unix_timestamp(),
        tv_nsec: time.nanosecond().into(),
    };
    let flags = TimerfdTimerFlags::ABSTIME | TimerfdTimerFlags::CANCEL_ON_SET;
    let spec = Itimerspec {
        it_interval: zero,
        it_value: value,
    };
    match timerfd_settime(timer.get_ref(), flags, &spec) {
        Ok(_) => {}
        Err(Errno::CANCELED) => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let expired = |timer: &AsyncFd<OwnedFd>| rustix::io::read(timer.get_ref(), &mut [0; 8]);
    loop {
        let mut ready = timer.readable().await?;
        match expired(&timer) {
            Err(Errno::AGAIN) => ready.clear_ready(),
            // The clock was changed.
            Ok(_) | Err(Errno::CANCELED) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use time::{Duration, OffsetDateTime};

    use super::sleep_until;

    #[tokio::test]
    async fn timers_end_at_the_given_time() {
        let end = OffsetDateTime::now_utc() + Duration::milliseconds(50);
        sleep_until(end).await.expect("sleep");
        assert!(OffsetDateTime::now_utc() >= end);
        // Times in the past do not wait.
        sleep_until(end - Duration::days(1)).await.expect("sleep");
        assert!(OffsetDateTime::now_utc() < end + Duration::seconds(5));
    }
}
