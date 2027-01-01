//! Idle-time decommit for pages.
//!
//! Advises the OS via [`crate::util::os::OSMemory::release_pages`] that physical pages backing
//! empty free extents, blocks, or regions are no longer needed once they have remained unused
//! for at least [`crate::util::options::Options::uncommit_delay_ms`].

use crate::mmtk::MMTK;
use crate::util::address::Address;
use crate::util::os::{OSMemory, OS};
use crate::vm::VMBinding;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

lazy_static! {
    static ref EPOCH: Instant = Instant::now();
}

/// Monotonic nanoseconds since the process-wide epoch (always `>= 1` so `0` can serve as an
/// unset sentinel for idle timestamps).
#[inline]
pub(crate) fn now_nanos() -> u64 {
    (EPOCH.elapsed().as_nanos().min(u64::MAX as u128) as u64).max(1)
}

/// Minimum wait floor for the background idle-uncommit thread to avoid spinning on tiny delays.
const MIN_BG_WAIT_NS: u64 = 5_000_000; // 5 ms

/// Backoff applied before retrying after `OS::release_pages` failure.
pub(crate) const RETRY_BACKOFF_NS: u64 = 1_000_000_000; // 1 s

/// Summary returned by a space or page-resource idle-decommit pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecommitResult {
    /// Physical bytes advised back to the OS during this pass.
    pub decommitted_bytes: usize,
    /// Remaining committed free bytes still waiting for `uncommit_delay_ms` to elapse.
    pub pending_bytes: usize,
    /// Earliest nanoseconds remaining until a pending committed extent becomes eligible
    /// (`u64::MAX` when no pending committed free extents exist).
    pub next_eligible_in_ns: u64,
}

impl Default for DecommitResult {
    fn default() -> Self {
        Self::empty()
    }
}

impl DecommitResult {
    /// Create an empty summary with zero decommitted/pending bytes and no upcoming deadline.
    #[inline(always)]
    pub const fn empty() -> Self {
        Self {
            decommitted_bytes: 0,
            pending_bytes: 0,
            next_eligible_in_ns: u64::MAX,
        }
    }

    /// Merge another pass summary into `self`, accumulating bytes and keeping the earliest deadline.
    #[inline(always)]
    pub fn merge(&mut self, other: Self) {
        self.decommitted_bytes = self
            .decommitted_bytes
            .saturating_add(other.decommitted_bytes);
        self.pending_bytes = self.pending_bytes.saturating_add(other.pending_bytes);
        if other.next_eligible_in_ns < self.next_eligible_in_ns {
            self.next_eligible_in_ns = other.next_eligible_in_ns;
        }
    }
}

#[inline(always)]
pub(crate) fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Relaxed))
}

/// Advise the OS to reclaim physical pages strictly inside `[start, start + bytes)`.
#[inline]
pub(crate) fn decommit_page_range(start: Address, bytes: usize) -> std::io::Result<usize> {
    if bytes == 0 || start.is_zero() {
        return Ok(0);
    }
    let os_page = OS::BYTES_IN_PAGE;
    let aligned_start = start.align_up(os_page);
    let aligned_end = (start + bytes).align_down(os_page);
    if aligned_end <= aligned_start {
        return Ok(0);
    }
    let len = aligned_end - aligned_start;
    match OS::release_pages(aligned_start, len) {
        Ok(()) => Ok(len),
        Err(e) => {
            debug!(
                "decommit_page_range({}, {} bytes) failed: {:?}",
                aligned_start, len, e
            );
            Err(e)
        }
    }
}

struct IdleUncommitState {
    /// True while the background thread is allowed to run (false during shutdown / pre-fork).
    running: bool,
    /// True when spawning or arming new wakeups is suppressed (shutdown / pre-fork).
    disabled: bool,
    /// True when at least one pending committed extent has a scheduled wakeup deadline.
    armed: bool,
    /// Earliest timestamp at which to run the next decommit pass.
    wake_at_ns: u64,
}

impl Default for IdleUncommitState {
    fn default() -> Self {
        Self {
            running: false,
            disabled: false,
            armed: false,
            wake_at_ns: u64::MAX,
        }
    }
}

/// Background thread that decommits idle empty pages after `uncommit_delay_ms`.
#[derive(Default)]
pub(crate) struct IdleUncommitThread {
    state: Mutex<IdleUncommitState>,
    cv: Condvar,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
    cancelled: AtomicBool,
}

impl IdleUncommitThread {
    /// Start the background thread if not already running and not disabled.
    /// Must be called outside `WorkerMonitor::sync` (e.g. `initialize_collection`, `after_fork`).
    pub(crate) fn start<VM: VMBinding>(&self, mmtk: &'static MMTK<VM>) {
        let mut handle = self.handle.lock().unwrap();
        if handle.is_some() {
            return;
        }
        {
            let mut st = self.state.lock().unwrap();
            if st.disabled {
                return;
            }
            st.running = true;
            self.cancelled.store(false, Ordering::Release);
        }
        match std::thread::Builder::new()
            .name("mmtk-uncommit".into())
            .spawn(move || Self::worker_loop(mmtk))
        {
            Ok(h) => {
                *handle = Some(h);
            }
            Err(e) => {
                warn!("failed to spawn mmtk-uncommit thread: {e}");
                let mut st = self.state.lock().unwrap();
                st.running = false;
                st.armed = false;
                st.wake_at_ns = u64::MAX;
            }
        }
    }

    /// Arm a wakeup `wait_ns` nanoseconds from now.
    pub(crate) fn schedule_wakeup(&self, wait_ns: u64) {
        if wait_ns == u64::MAX {
            return;
        }
        let target_ns = now_nanos().saturating_add(wait_ns.max(MIN_BG_WAIT_NS));
        let mut st = self.state.lock().unwrap();
        if st.disabled || !st.running {
            return;
        }
        if !st.armed || target_ns < st.wake_at_ns {
            st.wake_at_ns = target_ns;
            st.armed = true;
            self.cv.notify_one();
        }
    }

    fn worker_loop<VM: VMBinding>(mmtk: &'static MMTK<VM>) {
        let this = &mmtk.idle_uncommit;
        loop {
            {
                let mut st = this.state.lock().unwrap();
                while st.running && !st.armed {
                    st = this.cv.wait(st).unwrap();
                }
                if !st.running {
                    break;
                }
                let now = now_nanos();
                if now < st.wake_at_ns {
                    let dur = Duration::from_nanos(st.wake_at_ns - now);
                    let _ = this.cv.wait_timeout(st, dur).unwrap();
                    continue;
                }
                st.armed = false;
                st.wake_at_ns = u64::MAX;
            }

            let res = mmtk.decommit_idle_memory_with_cancel(Some(&this.cancelled));
            if res.decommitted_bytes > 0 {
                debug!(
                    "mmtk-uncommit: released {} KiB ({} KiB still pending)",
                    res.decommitted_bytes / 1024,
                    res.pending_bytes / 1024
                );
            }
            if res.pending_bytes > 0 && res.next_eligible_in_ns != u64::MAX {
                let next_ns =
                    now_nanos().saturating_add(res.next_eligible_in_ns.max(MIN_BG_WAIT_NS));
                let mut st = this.state.lock().unwrap();
                if st.running && !st.disabled && (!st.armed || next_ns < st.wake_at_ns) {
                    st.armed = true;
                    st.wake_at_ns = next_ns;
                }
            }
        }
    }

    /// Prevent any new wakeups/spawns and signal any in-flight decommit pass to abort promptly.
    pub(crate) fn disable(&self) {
        self.cancelled.store(true, Ordering::Release);
        let mut st = self.state.lock().unwrap();
        st.disabled = true;
        st.running = false;
        st.armed = false;
        st.wake_at_ns = u64::MAX;
        self.cv.notify_all();
    }

    /// Re-allow starting/waking the background thread after a fork completes.
    pub(crate) fn enable(&self) {
        let mut st = self.state.lock().unwrap();
        st.disabled = false;
        self.cancelled.store(false, Ordering::Release);
    }

    /// Stop and join the background thread if it was started.
    pub(crate) fn stop(&self) {
        self.disable();
        if let Some(h) = self.handle.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}
