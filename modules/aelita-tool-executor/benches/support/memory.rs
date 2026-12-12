//! 只在基准进程内计数。计时轮关闭堆统计，另起一轮统计所有线程的分配和释放。

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(windows)]
use windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS_EX;

struct Heap {
    enabled: AtomicBool,
    requests: AtomicUsize,
    requested: AtomicUsize,
    freed: AtomicUsize,
}

#[global_allocator]
static HEAP: Heap = Heap {
    enabled: AtomicBool::new(false),
    requests: AtomicUsize::new(0),
    requested: AtomicUsize::new(0),
    freed: AtomicUsize::new(0),
};

impl Heap {
    fn record(&self, size: usize) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.requested.fetch_add(size, Ordering::Relaxed);
    }
}

// SAFETY: 保持 System 的指针和布局契约。计数路径只操作原子整数，不分配内存。
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: 原样转交调用方提供的有效布局。
        let ptr = unsafe { System.alloc(layout) };
        if self.enabled.load(Ordering::Relaxed) && !ptr.is_null() {
            self.record(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: 由 System 按原布局分配并清零。
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if self.enabled.load(Ordering::Relaxed) && !ptr.is_null() {
            self.record(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if self.enabled.load(Ordering::Relaxed) {
            self.freed.fetch_add(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: 使用分配时的地址和布局交回同一分配器。
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: 旧地址、布局及新大小均由调用方按 GlobalAlloc 契约提供。
        let next = unsafe { System.realloc(ptr, layout, size) };
        if self.enabled.load(Ordering::Relaxed) && !next.is_null() {
            self.record(size);
            self.freed.fetch_add(layout.size(), Ordering::Relaxed);
        }
        next
    }
}

/// 每批独立计数，预热、准备数据和结果核验均在计数区间外。
pub fn start() {
    HEAP.requests.store(0, Ordering::Relaxed);
    HEAP.requested.store(0, Ordering::Relaxed);
    HEAP.enabled.store(true, Ordering::SeqCst);
}

pub fn stop() -> (usize, usize) {
    HEAP.enabled.store(false, Ordering::SeqCst);
    (
        HEAP.requests.load(Ordering::Relaxed),
        HEAP.requested.load(Ordering::Relaxed),
    )
}

/// 单独量出释放结果时交还分配器的字节数，避免用工作集下降量估计结果大小。
pub fn released_by_drop<T>(results: T) -> usize {
    HEAP.freed.store(0, Ordering::Relaxed);
    HEAP.enabled.store(true, Ordering::SeqCst);
    drop(results);
    HEAP.enabled.store(false, Ordering::SeqCst);
    HEAP.freed.load(Ordering::Relaxed)
}

/// 峰值是操作系统自进程启动以来的高水位。每组单独启动进程，避免前一批抬高读数。
#[cfg(windows)]
pub fn process() -> PROCESS_MEMORY_COUNTERS_EX {
    use std::io;
    use std::mem::size_of;
    use windows_sys::Win32::System::ProcessStatus::K32GetProcessMemoryInfo;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: size,
        ..Default::default()
    };
    // SAFETY: 当前进程伪句柄无需关闭，扩展结构在调用期间独占可写，传入其完整大小。
    let ok =
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut counters).cast(), size) };
    assert_ne!(ok, 0, "读取进程内存失败，{}", io::Error::last_os_error());
    counters
}
