//! Threads that help the audio thread through one block: `run` hands out jobs
//! 0..count to whoever is free, itself included, and returns when all are done.
//!
//! No locks and no allocation. The audio thread never waits for a thread to
//! wake up: a helper that comes late finds its job done. It waits only for jobs
//! that a helper has begun.
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How long a helper looks for more before it sleeps: a block's second phase follows its first at once.
const LINGER: Duration = Duration::from_micros(30);

#[derive(Clone, Copy)]
struct Job {
    data: *const (),
    call: unsafe fn(*const (), usize),
}
unsafe fn nothing(_: *const (), _: usize) {}

struct Shared {
    /// round (32 bits) | how many jobs (16) | the next one (16). In one word, so
    /// that a helper from an earlier round cannot take a job of this one unawares.
    ticket: AtomicU64,
    left: AtomicUsize,
    job: UnsafeCell<Job>,
    stop: AtomicBool,
}
// SAFETY: `job` is written only between rounds, and read only by who holds a ticket of the round.
unsafe impl Sync for Shared {}
unsafe impl Send for Shared {}

impl Shared {
    /// Does one job, if there is one.
    fn work(&self) -> bool {
        let mut ticket = self.ticket.load(Ordering::Acquire);
        loop {
            let (count, next) = ((ticket >> 16) & 0xffff, ticket & 0xffff);
            if next >= count {
                return false;
            }
            match self.ticket.compare_exchange_weak(ticket, ticket + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    // SAFETY: the round cannot end, nor `job` change, before this job counts as done.
                    unsafe {
                        let job = *self.job.get();
                        (job.call)(job.data, next as usize);
                    }
                    self.left.fetch_sub(1, Ordering::Release);
                    return true;
                }
                Err(now) => ticket = now,
            }
        }
    }
}

pub struct Pool {
    shared: Arc<Shared>,
    helpers: Vec<JoinHandle<()>>,
    round: u32,
}

impl Pool {
    /// `realtime`: helpers get the scheduling of an audio thread that has to be done within `block`.
    pub fn new(helpers: usize, realtime: Option<Duration>) -> Self {
        let shared = Arc::new(Shared {
            ticket: AtomicU64::new(0),
            left: AtomicUsize::new(0),
            job: UnsafeCell::new(Job { data: std::ptr::null(), call: nothing }),
            stop: AtomicBool::new(false),
        });
        let helpers = (0..helpers)
            .map(|n| {
                let shared = shared.clone();
                thread::Builder::new()
                    .name(format!("track-{n}"))
                    .spawn(move || {
                        crate::render::flush_denormals();
                        if let Some(block) = realtime {
                            make_realtime(block);
                        }
                        while !shared.stop.load(Ordering::Acquire) {
                            if shared.work() {
                                continue;
                            }
                            let since = Instant::now();
                            while since.elapsed() < LINGER && !shared.work() {
                                std::hint::spin_loop();
                            }
                            if since.elapsed() >= LINGER {
                                // An unpark since the last look makes this return at once.
                                thread::park();
                            }
                        }
                    })
                    .expect("cannot start a thread")
            })
            .collect();
        Self { shared, helpers, round: 0 }
    }


    /// Runs `job(0)` to `job(count - 1)`, each once, on any threads.
    pub fn run<F: Fn(usize) + Sync>(&mut self, count: usize, job: F) {
        if count <= 1 || self.helpers.is_empty() {
            return (0..count).for_each(job);
        }
        debug_assert!(count < 0xffff);
        unsafe fn call<F: Fn(usize)>(data: *const (), n: usize) {
            // SAFETY: `data` is the `job` below, which outlives the round.
            unsafe { (*(data as *const F))(n) }
        }
        // SAFETY: the last round is over (`left` was 0), so no one reads it.
        unsafe { *self.shared.job.get() = Job { data: &job as *const F as *const (), call: call::<F> } };
        self.shared.left.store(count, Ordering::Relaxed);
        self.round = self.round.wrapping_add(1);
        self.shared.ticket.store(u64::from(self.round) << 32 | (count as u64) << 16, Ordering::Release);
        for helper in self.helpers.iter().take(count - 1) {
            helper.thread().unpark();
        }
        while self.shared.work() {}
        let mut looks = 0u32;
        while self.shared.left.load(Ordering::Acquire) > 0 {
            looks += 1;
            if looks < 20_000 {
                std::hint::spin_loop();
            } else {
                thread::yield_now();
            }
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        for helper in self.helpers.drain(..) {
            helper.thread().unpark();
            let _ = helper.join();
        }
    }
}

/// The scheduling class of CoreAudio's own threads, for the calling thread.
#[cfg(target_os = "macos")]
fn make_realtime(block: Duration) {
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    #[repr(C)]
    struct TimeConstraint {
        period: u32,
        computation: u32,
        constraint: u32,
        preemptible: i32,
    }
    const THREAD_TIME_CONSTRAINT_POLICY: u32 = 2;
    extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> i32;
        fn pthread_self() -> *mut std::ffi::c_void;
        fn pthread_mach_thread_np(thread: *mut std::ffi::c_void) -> u32;
        fn thread_policy_set(thread: u32, flavor: u32, policy: *const TimeConstraint, count: u32) -> i32;
    }
    // SAFETY: plain calls into the system about this thread, with the struct the policy asks for (4 words).
    let result = unsafe {
        let mut base = Timebase { numer: 1, denom: 1 };
        mach_timebase_info(&mut base);
        let ticks = |d: f64| (d * base.denom as f64 / base.numer as f64) as u32;
        let ns = block.as_nanos() as f64;
        let policy = TimeConstraint { period: ticks(ns), computation: ticks(ns * 0.5), constraint: ticks(ns * 0.9), preemptible: 1 };
        thread_policy_set(pthread_mach_thread_np(pthread_self()), THREAD_TIME_CONSTRAINT_POLICY, &policy, 4)
    };
    if result != 0 {
        log::warn!("a track thread did not get realtime scheduling ({result})");
    }
}
/// The scheduling class Windows keeps for audio (MMCSS), for the calling thread, until it ends.
#[cfg(windows)]
pub fn make_realtime(_block: Duration) {
    use std::ffi::c_void;
    const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;
    #[link(name = "avrt")]
    extern "system" {
        fn AvSetMmThreadCharacteristicsW(task: *const u16, index: *mut u32) -> *mut c_void;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThread() -> *mut c_void;
        fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32;
    }
    let task: Vec<u16> = "Pro Audio\0".encode_utf16().collect();
    let mut index = 0;
    // SAFETY: plain calls into the system about this thread; `task` ends with a zero and outlives the call.
    unsafe {
        if AvSetMmThreadCharacteristicsW(task.as_ptr(), &mut index).is_null() {
            let error = std::io::Error::last_os_error();
            // The next best, which needs no service.
            let raised = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) != 0;
            log::warn!("an audio thread did not get Pro Audio scheduling ({error}); high priority instead: {raised}");
        }
    }
}
#[cfg(not(any(target_os = "macos", windows)))]
fn make_realtime(_block: Duration) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_job_once_and_none_after() {
        let mut pool = Pool::new(4, None);
        for round in 0..20_000usize {
            let count = round % 13;
            let done: Vec<AtomicUsize> = (0..count).map(|_| AtomicUsize::new(0)).collect();
            pool.run(count, |n| {
                done[n].fetch_add(1, Ordering::Relaxed);
            });
            assert!(done.iter().all(|d| d.load(Ordering::Relaxed) == 1));
        }
    }

    #[test]
    fn jobs_share_the_threads() {
        let mut pool = Pool::new(3, None);
        let seen = std::sync::Mutex::new(std::collections::HashSet::new());
        pool.run(4, |_| {
            thread::sleep(Duration::from_millis(30));
            seen.lock().unwrap().insert(thread::current().id());
        });
        assert_eq!(seen.into_inner().unwrap().len(), 4);
    }
}
