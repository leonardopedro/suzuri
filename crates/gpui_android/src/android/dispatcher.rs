//! Foreground and background executors for the Android platform.
//!
//! `android_main` owns the run loop, so foreground work is queued and drained
//! by [`AndroidPlatform::run`](super::AndroidPlatform) between polls. Queueing
//! wakes the looper rather than blocking the caller, because most foreground
//! work is produced by background threads.
//!
//! The NDK exposes no thread-pool integration, so background work runs on a
//! small pool of plain threads.

use android_activity::AndroidAppWaker;
use gpui::{PlatformDispatcher, Priority, RunnableVariant};
use parking_lot::{Condvar, Mutex};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, VecDeque},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

pub(super) struct AndroidDispatcher {
    main_thread_id: thread::ThreadId,
    foreground: Arc<ForegroundQueue>,
    timers: TimerQueue,
    pub(super) background: Arc<BackgroundPool>,
}

impl AndroidDispatcher {
    pub(super) fn new() -> Self {
        let foreground = Arc::new(ForegroundQueue::default());
        Self {
            main_thread_id: thread::current().id(),
            timers: TimerQueue::new(foreground.clone()),
            foreground,
            background: Arc::new(BackgroundPool::new()),
        }
    }

    /// Installs the waker that interrupts `poll_events` for queued foreground
    /// work. Called once the run loop owns an [`AndroidApp`](android_activity::AndroidApp).
    pub(super) fn set_waker(&self, waker: AndroidAppWaker) {
        *self.foreground.waker.lock() = Some(waker);
    }

    /// Runs queued main-thread work, including work it queues in turn.
    pub(super) fn run_foreground_tasks(&self) -> bool {
        let mut ran_any = false;
        while let Some(runnable) = self.foreground.pop() {
            ran_any = true;
            runnable.run();
        }
        ran_any
    }

    pub(super) fn waker(&self) -> Option<AndroidAppWaker> {
        self.foreground.waker.lock().clone()
    }
}

// Both executors share this dispatcher, as on Linux: `dispatch` is background
// work and `dispatch_on_main_thread` is queued for the run loop. GPUI also asks
// the background executor whether the current thread is the main thread when it
// constructs an `App`, so a pool that always answered `false` would panic.
impl PlatformDispatcher for AndroidDispatcher {
    fn is_main_thread(&self) -> bool {
        thread::current().id() == self.main_thread_id
    }

    fn dispatch(&self, runnable: RunnableVariant, priority: Priority) {
        self.background.enqueue(runnable, priority);
    }

    fn dispatch_on_main_thread(&self, runnable: RunnableVariant, priority: Priority) {
        self.foreground.push(runnable, priority);
    }

    fn dispatch_after(&self, duration: Duration, runnable: RunnableVariant) {
        self.timers.push(Instant::now() + duration, runnable);
    }

    fn spawn_realtime(&self, f: Box<dyn FnOnce() + Send>) {
        spawn_detached(f);
    }
}

#[derive(Default)]
struct ForegroundQueue {
    high: Mutex<VecDeque<RunnableVariant>>,
    medium: Mutex<VecDeque<RunnableVariant>>,
    low: Mutex<VecDeque<RunnableVariant>>,
    waker: Mutex<Option<AndroidAppWaker>>,
}

impl ForegroundQueue {
    fn push(&self, runnable: RunnableVariant, priority: Priority) {
        match priority {
            Priority::RealtimeAudio | Priority::High => self.high.lock().push_back(runnable),
            Priority::Medium => self.medium.lock().push_back(runnable),
            Priority::Low => self.low.lock().push_back(runnable),
        }
        if let Some(waker) = self.waker.lock().as_ref() {
            waker.wake();
        }
    }

    fn pop(&self) -> Option<RunnableVariant> {
        self.high
            .lock()
            .pop_front()
            .or_else(|| self.medium.lock().pop_front())
            .or_else(|| self.low.lock().pop_front())
    }

}

struct TimerEntry {
    deadline: Instant,
    sequence: u64,
    runnable: RunnableVariant,
}

impl PartialEq for TimerEntry {
    fn eq(&self, other: &Self) -> bool {
        self.deadline == other.deadline && self.sequence == other.sequence
    }
}

impl Eq for TimerEntry {}

impl PartialOrd for TimerEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TimerEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.deadline
            .cmp(&other.deadline)
            .then_with(|| self.sequence.cmp(&other.sequence))
    }
}

struct TimerQueue {
    shared: Arc<TimerQueueShared>,
}

struct TimerQueueShared {
    state: Mutex<TimerQueueState>,
    condvar: Condvar,
}

struct TimerQueueState {
    heap: BinaryHeap<Reverse<TimerEntry>>,
    next_sequence: u64,
}

impl TimerQueue {
    fn new(foreground: Arc<ForegroundQueue>) -> Self {
        let shared = Arc::new(TimerQueueShared {
            state: Mutex::new(TimerQueueState {
                heap: BinaryHeap::new(),
                next_sequence: 0,
            }),
            condvar: Condvar::new(),
        });
        // The thread owns a reference to the shared state, so the queue outlives
        // the platform and the thread exits only when the process does.
        if let Err(error) = thread::Builder::new()
            .name("gpui-android-timers".into())
            .spawn({
                let shared = shared.clone();
                move || run_timer_thread(&shared, &foreground)
            })
        {
            log::error!("gpui android: failed to start the timer thread: {error}");
        }
        Self { shared }
    }

    fn push(&self, deadline: Instant, runnable: RunnableVariant) {
        let mut state = self.shared.state.lock();
        let sequence = state.next_sequence;
        state.next_sequence = state.next_sequence.wrapping_add(1);
        state.heap.push(Reverse(TimerEntry {
            deadline,
            sequence,
            runnable,
        }));
        drop(state);
        self.shared.condvar.notify_one();
    }
}

fn run_timer_thread(shared: &TimerQueueShared, foreground: &ForegroundQueue) {
    let mut state = shared.state.lock();
    loop {
        let Some(Reverse(entry)) = state.heap.peek() else {
            shared.condvar.wait(&mut state);
            continue;
        };
        let now = Instant::now();
        if now < entry.deadline {
            let timeout = entry.deadline - now;
            shared.condvar.wait_for(&mut state, timeout);
            continue;
        }
        let Some(Reverse(entry)) = state.heap.pop() else {
            continue;
        };
        drop(state);
        // Timers registered on the main dispatcher must run there too.
        foreground.push(entry.runnable, Priority::Medium);
        state = shared.state.lock();
    }
}

pub(super) struct BackgroundPool {
    shared: Arc<BackgroundShared>,
}

struct BackgroundShared {
    queue: Mutex<BackgroundQueue>,
    condvar: Condvar,
}

#[derive(Default)]
struct BackgroundQueue {
    pending: VecDeque<RunnableVariant>,
    shutdown: bool,
}

impl BackgroundPool {
    fn new() -> Self {
        let workers = thread::available_parallelism()
            .map(|parallelism| parallelism.get())
            .unwrap_or(2)
            .max(2);
        let shared = Arc::new(BackgroundShared {
            queue: Mutex::new(BackgroundQueue::default()),
            condvar: Condvar::new(),
        });
        for index in 0..workers {
            let shared = shared.clone();
            if let Err(error) = thread::Builder::new()
                .name(format!("gpui-android-bg-{index}"))
                .spawn(move || run_background_worker(&shared))
            {
                log::error!("gpui android: failed to start a background worker: {error}");
            }
        }
        Self { shared }
    }
}

fn run_background_worker(shared: &BackgroundShared) {
    let mut queue = shared.queue.lock();
    loop {
        if let Some(runnable) = queue.pending.pop_front() {
            drop(queue);
            runnable.run();
            queue = shared.queue.lock();
            continue;
        }
        if queue.shutdown {
            return;
        }
        shared.condvar.wait(&mut queue);
    }
}

impl BackgroundPool {
    fn enqueue(&self, runnable: RunnableVariant, _priority: Priority) {
        let mut queue = self.shared.queue.lock();
        queue.pending.push_back(runnable);
        drop(queue);
        self.shared.condvar.notify_one();
    }
}

impl Drop for BackgroundPool {
    fn drop(&mut self) {
        let mut queue = self.shared.queue.lock();
        queue.shutdown = true;
        drop(queue);
        self.shared.condvar.notify_all();
    }
}

fn spawn_detached(f: Box<dyn FnOnce() + Send>) {
    if let Err(error) = thread::Builder::new()
        .name("gpui-android-task".into())
        .spawn(f)
    {
        log::error!("gpui android: failed to spawn a task thread: {error}");
    }
}
