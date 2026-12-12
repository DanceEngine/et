//! 仅统计当前测试线程向系统分配器提交的请求，与同时运行的其他用例隔离。

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Instant;

struct Counter;

thread_local! {
    static TOTAL: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

fn record(size: usize) {
    let (calls, bytes) = TOTAL.get();
    TOTAL.set((calls.wrapping_add(1), bytes.wrapping_add(size)));
}

// SAFETY: 计数只访问无析构、常量初始化的线程本地整数，所有分配与释放委托给同一个系统分配器。
unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        // SAFETY: 原样传递调用方保证合法的布局。
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: 地址和布局与系统分配器返回的块一致。
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(new_size);
        // SAFETY: 旧块及新大小均沿用调用方提供的值。
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counter = Counter;

pub struct Measurement {
    start: Instant,
    before: (usize, usize),
}

impl Measurement {
    pub fn start() -> Self {
        Self {
            start: Instant::now(),
            before: TOTAL.get(),
        }
    }

    pub fn report(self, stage: &str) -> usize {
        let elapsed = self.start.elapsed();
        let (calls, bytes) = TOTAL.get();
        let calls = calls - self.before.0;
        let bytes = bytes - self.before.1;
        println!("{stage} 耗时 {elapsed:?}，分配 {calls} 次，共请求 {bytes} 字节");
        calls
    }
}
