//! Scheduling policy: input/rendering, searches, then bulk maintenance.

use parking_lot::Mutex;
use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_BELOW_NORMAL};

fn priority(value: i32) {
    if unsafe { SetThreadPriority(GetCurrentThread(), value) } == 0 {
        log::warn!("thread scheduling: {}", std::io::Error::last_os_error());
    }
}

pub fn ui() {
    priority(THREAD_PRIORITY_ABOVE_NORMAL);
}

pub fn search() {
    // CPU priority only: searches must retain normal disk and memory priorities.
    priority(THREAD_PRIORITY_BELOW_NORMAL);
}

pub fn configure_search_pool() {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(1).max(1));
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("search-{i}"))
        .start_handler(|_| search())
        .build_global()
        .expect("search pool");
}

pub fn enter() {
    // Background mode lowers CPU, I/O and memory scheduling priorities. It is not
    // inherited by newly spawned threads, so every maintenance worker enters it.
    if unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) } == 0 {
        log::warn!("background scheduling: {}", std::io::Error::last_os_error());
    }
}

pub struct Maintenance {
    pool: rayon::ThreadPool,
    gate: Mutex<()>,
}

impl Maintenance {
    pub fn new() -> Self {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(2));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("maintenance-{i}"))
            .start_handler(|_| enter())
            .build()
            .expect("maintenance pool");
        Self { pool, gate: Mutex::new(()) }
    }

    pub fn run<T: Send>(&self, f: impl FnOnce() -> T + Send) -> T {
        // Serialize bulk disk/memory work across volumes. Journal updates do not
        // take this gate, and searches never run in maintenance background mode.
        let _guard = self.gate.lock();
        self.pool.install(f)
    }
}
