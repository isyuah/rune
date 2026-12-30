//! Guarded Windows heap decommit (`HeapOptimizeResources` + `HeapCompact`) off the UI thread.
//!
//! After startup DX12 PSO compilation (`dxilconv.dll` / GPU driver compiler) and at idle rest,
//! Windows NT/LFH heaps keep freed segments committed in private bytes and private working set.
//! Calling `HeapSetInformation(NULL, HeapOptimizeResources, ...)` asks the Windows heap manager to
//! decommit unused free ranges across every NT heap in the process (including CRT, DirectWrite,
//! Media Foundation, and GPU driver heaps) without touching live allocations or paging active
//! working-set pages.
//!
//! When a window goes out of sight or releases its live GPU (`maybe_trim_heap_hidden`), we also
//! trim the process working set once (`SetProcessWorkingSetSizeEx(GetCurrentProcess(), -1, -1, 0)`)
//! so background/tray windows stay lean without causing soft page faults during active rendering.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use rune_win32::Win32::System::Memory::{
    GetProcessHeap, HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, HEAP_OPTIMIZE_RESOURCES_INFORMATION,
    HeapCompact, HeapOptimizeResources, HeapSetInformation, SetProcessWorkingSetSizeEx,
};
use rune_win32::Win32::System::Threading::GetCurrentProcess;

use super::{PostCompileTrim, TrimEffect, TrimEvent, TrimState, step, trim_enabled};

struct Coordinator {
    state: Mutex<TrimState>,
    done: Condvar,
}

static COORD: OnceLock<Coordinator> = OnceLock::new();
static POST_COMPILE: Mutex<PostCompileTrim> = Mutex::new(PostCompileTrim::Pending);
static TRIM_CALLS: AtomicU64 = AtomicU64::new(0);
static LAST_TRIM_NANOS: AtomicU64 = AtomicU64::new(0);

fn coord() -> &'static Coordinator {
    COORD.get_or_init(|| Coordinator {
        state: Mutex::new(TrimState::default()),
        done: Condvar::new(),
    })
}

struct InFlightGuard {
    post_compile: bool,
    completed: bool,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.post_compile {
            POST_COMPILE
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .finish(self.completed);
        } else {
            let c = coord();
            {
                let mut g = c.state.lock().unwrap_or_else(PoisonError::into_inner);
                let _ = step(&mut g, TrimEvent::Finished { now: crate::time::now() });
            }
            c.done.notify_all();
        }
    }
}

fn decommit_process_heaps(trim_working_set: bool) {
    let t0 = crate::time::now();
    let info = HEAP_OPTIMIZE_RESOURCES_INFORMATION {
        Version: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION,
        Flags: 0,
    };
    // SAFETY: documented Win8.1+ `HeapSetInformation(NULL, HeapOptimizeResources, ...)` optimizes
    // all process NT heaps without invalidating live allocations; `HeapCompact` compacts the
    // default process heap. Passing `usize::MAX` for both limits to `SetProcessWorkingSetSizeEx`
    // is Windows' documented working-set empty request (called only when hidden/out-of-sight).
    unsafe {
        let _ = HeapSetInformation(
            std::ptr::null_mut(),
            HeapOptimizeResources,
            (&raw const info).cast(),
            size_of::<HEAP_OPTIMIZE_RESOURCES_INFORMATION>(),
        );
        let heap = GetProcessHeap();
        if !heap.is_null() {
            let _ = HeapCompact(heap, 0);
        }
        if trim_working_set {
            let _ = SetProcessWorkingSetSizeEx(GetCurrentProcess(), usize::MAX, usize::MAX, 0);
        }
    }
    let elapsed_ns = t0.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
    LAST_TRIM_NANOS.store(elapsed_ns, Ordering::Relaxed);
    TRIM_CALLS.fetch_add(1, Ordering::Relaxed);
}

#[doc(hidden)]
pub fn maybe_trim_heap_post_compile() {
    if !trim_enabled()
        || !POST_COMPILE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_start()
    {
        return;
    }
    let mut guard = InFlightGuard { post_compile: true, completed: false };
    let _ = rune_core::task::spawn("win-heap-trim-startup", move || {
        if trim_enabled() {
            decommit_process_heaps(false);
        }
        guard.completed = true;
        drop(guard);
    });
}

fn spawn_rest_trim(task_name: &'static str, trim_working_set: bool) {
    if !trim_enabled() {
        return;
    }
    let c = coord();
    let should_spawn = {
        let mut g = c.state.lock().unwrap_or_else(PoisonError::into_inner);
        step(&mut g, TrimEvent::Rested { now: crate::time::now() })
            .into_iter()
            .any(|e| matches!(e, TrimEffect::Trim))
    };
    if !should_spawn {
        return;
    }
    let mut guard = InFlightGuard { post_compile: false, completed: false };
    let _ = rune_core::task::spawn(task_name, move || {
        if trim_enabled() {
            decommit_process_heaps(trim_working_set);
        }
        guard.completed = true;
        drop(guard);
    });
}

#[doc(hidden)]
pub fn maybe_trim_heap() {
    spawn_rest_trim("win-heap-trim", false);
}

#[doc(hidden)]
pub fn maybe_trim_heap_hidden() {
    spawn_rest_trim("win-heap-trim-hidden", true);
}

#[doc(hidden)]
pub fn wait_idle() {
    let c = coord();
    let mut g = c.state.lock().unwrap_or_else(PoisonError::into_inner);
    while matches!(*g, TrimState::Running) {
        g = c.done.wait(g).unwrap_or_else(PoisonError::into_inner);
    }
}

#[doc(hidden)]
pub fn trim_calls() -> u64 {
    TRIM_CALLS.load(Ordering::Relaxed)
}

#[doc(hidden)]
pub fn last_trim_duration() -> Duration {
    Duration::from_nanos(LAST_TRIM_NANOS.load(Ordering::Relaxed))
}

#[doc(hidden)]
pub fn reset_cooldown_for_test() {
    let c = coord();
    let mut g = c.state.lock().unwrap_or_else(PoisonError::into_inner);
    if matches!(*g, TrimState::Idle { .. }) {
        *g = TrimState::Idle { last_done: None };
    }
}
