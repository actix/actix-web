use std::{
    cell::Cell,
    fmt::{self, Write},
    rc::Rc,
    time::{Duration, SystemTime},
};

use tokio::{
    sync::Notify,
    task::{spawn_local, JoinHandle},
    time::{sleep_until, Instant},
};

/// "Thu, 01 Jan 1970 00:00:00 GMT".len()
pub(crate) const DATE_VALUE_LENGTH: usize = 29;

#[derive(Clone, Copy)]
pub(crate) struct Date {
    pub(crate) bytes: [u8; DATE_VALUE_LENGTH],
    pos: usize,
}

impl Date {
    fn new() -> Date {
        let mut date = Date {
            bytes: [0; DATE_VALUE_LENGTH],
            pos: 0,
        };
        date.update();
        date
    }

    fn update(&mut self) {
        self.pos = 0;
        write!(self, "{}", httpdate::HttpDate::from(SystemTime::now())).unwrap();
    }
}

impl fmt::Write for Date {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let len = s.len();
        self.bytes[self.pos..self.pos + len].copy_from_slice(s.as_bytes());
        self.pos += len;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    /// The timer is parked. The next read must refresh both values.
    Idle,
    /// No reads since the last refresh.
    Fresh,
    /// At least one read since the last refresh. Keep the timer running.
    Used,
}

struct Cache {
    current: Cell<(Date, Instant)>,
    state: Cell<State>,
    wake: Notify,
}

impl Cache {
    #[inline]
    fn get(&self) -> (Date, Instant) {
        match self.state.get() {
            State::Used => {}
            State::Fresh => self.state.set(State::Used),
            State::Idle => self.restart(),
        }

        self.current.get()
    }

    #[cold]
    fn restart(&self) {
        self.refresh();
        self.wake.notify_one();
    }

    fn refresh(&self) {
        self.current.set((Date::new(), Instant::now()));
        self.state.set(State::Fresh);
    }
}

/// Caches the HTTP date and the clock used for connection deadlines on each worker.
pub(crate) struct DateService {
    cache: Rc<Cache>,
    handle: JoinHandle<()>,
}

impl DateService {
    pub(crate) fn new() -> Self {
        let cache = Rc::new(Cache {
            current: Cell::new((Date::new(), Instant::now())),
            state: Cell::new(State::Idle),
            wake: Notify::new(),
        });

        let timer = Rc::clone(&cache);
        let handle = spawn_local(async move {
            #[cfg(test)]
            let _notify = crate::notify_on_drop::NotifyOnDrop::new();

            loop {
                timer.wake.notified().await;

                loop {
                    let deadline = timer.current.get().1 + Duration::from_millis(500);
                    sleep_until(deadline).await;

                    if timer.state.get() == State::Fresh {
                        timer.state.set(State::Idle);
                        break;
                    }

                    timer.refresh();
                }
            }
        });

        DateService { cache, handle }
    }

    pub(crate) fn now(&self) -> std::time::Instant {
        self.cache.get().1.into_std()
    }

    pub(crate) fn with_date<F: FnMut(&Date)>(&self, mut f: F) {
        f(&self.cache.get().0);
    }
}

impl fmt::Debug for DateService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DateService").finish_non_exhaustive()
    }
}

impl Drop for DateService {
    fn drop(&mut self) {
        // stop the timer update async task on drop.
        self.handle.abort();
    }
}
