#![allow(non_snake_case)]

use libc::{c_int, c_void, size_t};
use std::cell::Cell;
use std::fmt::Write;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use std::cell::UnsafeCell;

// fn-pointes
type MallocFn = unsafe extern "C" fn(size_t) -> *mut c_void;
type FreeFn = unsafe extern "C" fn(*mut c_void);
type ReallocFn = unsafe extern "C" fn(*mut c_void, size_t) -> *mut c_void;

static REAL_MALLOC: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static REAL_FREE: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static REAL_CALLOC: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static REAL_REALLOC: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

static LOG_FD: AtomicI32 = AtomicI32::new(2);
static LOG_IS_FILE: AtomicBool = AtomicBool::new(false);
static INTERVAL_MS: AtomicU64 = AtomicU64::new(1000);
static QUIET_MODE: AtomicBool = AtomicBool::new(false);

//static mut BOOTSTRAP_BUF: [u8; 4096] = [0; 4096];

#[repr(transparent)]
struct SyncUnsafeCell<T>(UnsafeCell<T>);
unsafe impl<T: Sync> Sync for SyncUnsafeCell<T> {}

const BOOTSTRAP_SIZE: usize = 4096; // Use your actual buffer size
static BOOTSTRAP_BUF: SyncUnsafeCell<[u8; BOOTSTRAP_SIZE]> = 
    SyncUnsafeCell(UnsafeCell::new([0; BOOTSTRAP_SIZE]));

static BOOTSTRAP_OFFSET: AtomicUsize = AtomicUsize::new(0);
static INITIALIZING: AtomicBool = AtomicBool::new(false);

unsafe fn parse_u64_cstr(ptr: *const libc::c_char) -> Option<u64> {
    if ptr.is_null() {
        return None;
    }
    let mut val: u64 = 0;
    let mut i = 0;
    let mut has_digits = false;
    loop {
        let b = *ptr.add(i) as u8;
        if b == 0 {
            break;
        }
        if b.is_ascii_digit() {
            has_digits = true;
            val = val.saturating_mul(10).saturating_add((b - b'0') as u64);
        } else {
            return None;
        }
        i += 1;
    }
    if has_digits && val > 0 { Some(val) } else { None }
}

unsafe fn parse_bool_cstr(ptr: *const libc::c_char) -> bool {
    if ptr.is_null() {
        return false;
    }
    let first = *ptr as u8;
    matches!(first, b'1' | b't' | b'T' | b'y' | b'Y')
}

unsafe fn parse_env_config() {
    let quiet_ptr = libc::getenv(b"MEM_OPT_QUIET\0".as_ptr() as *const _);
    if parse_bool_cstr(quiet_ptr) {
        QUIET_MODE.store(true, Ordering::Relaxed);
    }

    let interval_ptr = libc::getenv(b"MEM_OPT_INTERVAL\0".as_ptr() as *const _);
    if let Some(ms) = parse_u64_cstr(interval_ptr) {
        INTERVAL_MS.store(ms, Ordering::Relaxed);
    }

    let log_path_ptr = libc::getenv(b"MEM_OPT_LOG\0".as_ptr() as *const _);
    if !log_path_ptr.is_null() && *log_path_ptr != 0 {
        let fd = libc::open(
            log_path_ptr,
            libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND | libc::O_CLOEXEC,
            0o644,
        );
        if fd >= 0 {
            LOG_FD.store(fd, Ordering::Relaxed);
            LOG_IS_FILE.store(true, Ordering::Relaxed);
        }
    }
}

unsafe fn resolve_symbols() {
    if !REAL_MALLOC.load(Ordering::Acquire).is_null() {
        return;
    }
    if INITIALIZING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    let m = libc::dlsym(libc::RTLD_NEXT, b"malloc\0".as_ptr() as *const _);
    let f = libc::dlsym(libc::RTLD_NEXT, b"free\0".as_ptr() as *const _);
    let c = libc::dlsym(libc::RTLD_NEXT, b"calloc\0".as_ptr() as *const _);
    let r = libc::dlsym(libc::RTLD_NEXT, b"realloc\0".as_ptr() as *const _);

    REAL_FREE.store(f, Ordering::Release);
    REAL_CALLOC.store(c, Ordering::Release);
    REAL_REALLOC.store(r, Ordering::Release);
    REAL_MALLOC.store(m, Ordering::Release);
}

// multi-size cfg and stats
const NUM_CLASSES: usize = 4;
const SIZE_CLASSES: [usize; NUM_CLASSES] = [64, 256, 512, 1024];
const CLASS_CAPS: [usize; NUM_CLASSES] = [128, 128, 64, 64];

#[inline(always)]
fn size_to_class(size: usize) -> Option<usize> {
    if size <= 64 {
        Some(0)
    } else if size <= 256 {
        Some(1)
    } else if size <= 512 {
        Some(2)
    } else if size <= 1024 {
        Some(3)
    } else {
        None
    }
}

struct Stats {
    current_bytes: AtomicUsize,
    peak_bytes: AtomicUsize,
    total_allocs: AtomicUsize,
    total_deallocs: AtomicUsize,
    total_bytes: AtomicUsize,
    class_hits: [AtomicUsize; NUM_CLASSES],
}

impl Stats {
    const fn new() -> Self {
        Self {
            current_bytes: AtomicUsize::new(0),
            peak_bytes: AtomicUsize::new(0),
            total_allocs: AtomicUsize::new(0),
            total_deallocs: AtomicUsize::new(0),
            total_bytes: AtomicUsize::new(0),
            class_hits: [
                AtomicUsize::new(0),
                AtomicUsize::new(0),
                AtomicUsize::new(0),
                AtomicUsize::new(0),
            ],
        }
    }

    fn record_alloc(&self, size: usize, hit_class: Option<usize>) {
        let curr = self.current_bytes.fetch_add(size, Ordering::Relaxed) + size;
        self.total_allocs.fetch_add(1, Ordering::Relaxed);
        self.total_bytes.fetch_add(size, Ordering::Relaxed);

        if let Some(idx) = hit_class {
            self.class_hits[idx].fetch_add(1, Ordering::Relaxed);
        }

        let mut peak = self.peak_bytes.load(Ordering::Relaxed);
        while curr > peak {
            match self.peak_bytes.compare_exchange_weak(
                peak,
                curr,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(p) => peak = p,
            }
        }
    }

    fn record_dealloc(&self, size: usize) {
        self.current_bytes.fetch_sub(size, Ordering::Relaxed);
        self.total_deallocs.fetch_add(1, Ordering::Relaxed);
    }
}

static STATS: Stats = Stats::new();
static RUNNING: AtomicBool = AtomicBool::new(true);
static mut START_TIME: Option<Instant> = None;

struct StackWriter {
    buf: [u8; 2048],
    pos: usize,
}

impl StackWriter {
    fn new() -> Self {
        Self {
            buf: [0; 2048],
            pos: 0,
        }
    }
    fn flush(&self) {
        if self.pos > 0 {
            let fd = LOG_FD.load(Ordering::Relaxed);
            unsafe {
                libc::write(fd, self.buf.as_ptr() as *const c_void, self.pos);
            }
        }
    }
}

impl Write for StackWriter {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let bytes = s.as_bytes();
        let avail = self.buf.len() - self.pos;
        let to_copy = bytes.len().min(avail);
        self.buf[self.pos..self.pos + to_copy].copy_from_slice(&bytes[..to_copy]);
        self.pos += to_copy;
        Ok(())
    }
}

// multi-size thread-local / header / meta
#[repr(C, align(16))]
struct BlockHeader {
    size: usize,
    magic: usize,
}

const MAGIC: usize = 0xCAFE_BABE_DEAD_BEEF;
const HEADER_SIZE: usize = std::mem::size_of::<BlockHeader>();

#[repr(C)]
struct FreeNode {
    next: *mut FreeNode,
}

#[derive(Copy, Clone)]
struct ClassBin {
    head: *mut FreeNode,
    count: usize,
}

impl ClassBin {
    const fn empty() -> Self {
        Self {
            head: ptr::null_mut(),
            count: 0,
        }
    }
}

#[derive(Copy, Clone)]
struct MultiPool {
    bins: [ClassBin; NUM_CLASSES],
}

impl MultiPool {
    const fn new() -> Self {
        Self {
            bins: [ClassBin::empty(); NUM_CLASSES],
        }
    }
}

thread_local! {
    static THREAD_POOL: Cell<MultiPool> = const { Cell::new(MultiPool::new()) };
    static IN_HOOK: Cell<bool> = const { Cell::new(false) };
}

unsafe fn alloc_internal(size: size_t) -> *mut c_void {
    if size == 0 {
        return ptr::null_mut();
    }

    let m_ptr = REAL_MALLOC.load(Ordering::Acquire);
    if m_ptr.is_null() {
        if !INITIALIZING.load(Ordering::Acquire) {
            resolve_symbols();
        }
        let m_ptr_after = REAL_MALLOC.load(Ordering::Acquire);
        if m_ptr_after.is_null() {
            let aligned_size = (size + 15) & !15;
            let offset = BOOTSTRAP_OFFSET.fetch_add(aligned_size, Ordering::SeqCst);
            if offset + aligned_size <= (BOOTSTRAP_BUF.0.get() as *const [u8]).len() {
                return BOOTSTRAP_BUF.0.get().cast::<u8>().add(offset) as *mut c_void;
            }
            return ptr::null_mut();
        }
    }

    let reentrant = IN_HOOK.with(|h| {
        if h.get() {
            true
        } else {
            h.set(true);
            false
        }
    });

    if reentrant {
        let real_malloc: MallocFn = std::mem::transmute(REAL_MALLOC.load(Ordering::Acquire));
        return real_malloc(size);
    }

    let mut user_ptr = ptr::null_mut();
    let mut hit_class = None;
    let class_idx = size_to_class(size);

    if let Some(idx) = class_idx {
        THREAD_POOL.with(|cell| {
            let mut pool = cell.get();
            if !pool.bins[idx].head.is_null() {
                let node = pool.bins[idx].head;
                pool.bins[idx].head = (*node).next;
                pool.bins[idx].count -= 1;
                cell.set(pool);

                let header = node as *mut BlockHeader;
                (*header).size = size;
                (*header).magic = MAGIC;
                user_ptr = (header as *mut u8).add(HEADER_SIZE) as *mut c_void;
                hit_class = Some(idx);
            }
        });
    }

    if user_ptr.is_null() {
        let alloc_size = match class_idx {
            Some(idx) => SIZE_CLASSES[idx],
            None => size,
        };
        let total_size = HEADER_SIZE + alloc_size;
        let real_malloc: MallocFn = std::mem::transmute(REAL_MALLOC.load(Ordering::Acquire));
        let raw = real_malloc(total_size);
        if !raw.is_null() {
            let header = raw as *mut BlockHeader;
            (*header).size = size;
            (*header).magic = MAGIC;
            user_ptr = (raw as *mut u8).add(HEADER_SIZE) as *mut c_void;
        }
    }
    
    if !user_ptr.is_null() {
        STATS.record_alloc(size, hit_class);
    }
    
    IN_HOOK.with(|h| h.set(false));
    user_ptr
}

unsafe fn free_internal(ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    let buf_start = BOOTSTRAP_BUF.0.get() as usize;
    let buf_end = buf_start + (BOOTSTRAP_BUF.0.get() as *const [u8]).len();
    let addr = ptr as usize;
    if addr >= buf_start && addr < buf_end {
        return;
    }
    let f_ptr = REAL_FREE.load(Ordering::Acquire);
    if f_ptr.is_null() {
        return;
    }
    let raw = (ptr as *mut u8).sub(HEADER_SIZE);
    let header = raw as *mut BlockHeader;
    if (*header).magic != MAGIC {
        let real_free: FreeFn = std::mem::transmute(f_ptr);
        real_free(ptr);
        return;
    }
    let size = (*header).size;
    (*header).magic = 0;
    STATS.record_dealloc(size);
    
    if let Some(idx) = size_to_class(size) {
        let mut cached = false;
        THREAD_POOL.with(|cell| {
            let mut pool = cell.get();
            if pool.bins[idx].count < CLASS_CAPS[idx] {
                let node = raw as *mut FreeNode;
                (*node).next = pool.bins[idx].head;
                pool.bins[idx].head = node;
                pool.bins[idx].count += 1;
                cell.set(pool);
                cached = true;
            }
        });
        if cached {
            return;
        }
    }
    let real_free: FreeFn = std::mem::transmute(f_ptr);
    real_free(raw as *mut c_void);
}

// exports for LD_PRELOAD
#[no_mangle]
pub unsafe extern "C" fn malloc(size: size_t) -> *mut c_void {
    alloc_internal(size)
}

#[no_mangle]
pub unsafe extern "C" fn free(ptr: *mut c_void) {
    free_internal(ptr)
}

#[no_mangle]
pub unsafe extern "C" fn calloc(nmemb: size_t, size: size_t) -> *mut c_void {
    let total = match nmemb.checked_mul(size) {
        Some(t) => t,
        None => return ptr::null_mut(),
    };
    let ptr = alloc_internal(total);
    if !ptr.is_null() {
        ptr::write_bytes(ptr as *mut u8, 0, total);
    }
    ptr
}

#[no_mangle]
pub unsafe extern "C" fn realloc(ptr: *mut c_void, size: size_t) -> *mut c_void {
    if ptr.is_null() {
        return alloc_internal(size);
    }
    if size == 0 {
        free_internal(ptr);
        return ptr::null_mut();
    }
    let raw = (ptr as *mut u8).sub(HEADER_SIZE);
    let header = raw as *mut BlockHeader;
    let old_size = if (*header).magic == MAGIC {
        (*header).size
    } else {
        let r_ptr = REAL_REALLOC.load(Ordering::Acquire);
        if !r_ptr.is_null() {
            let real_realloc: ReallocFn = std::mem::transmute(r_ptr);
            return real_realloc(ptr, size);
        }
        return ptr::null_mut();
    };

    if let (Some(old_cls), Some(new_cls)) = (size_to_class(old_size), size_to_class(size)) {
        if old_cls == new_cls {
            let delta = size as isize - old_size as isize;
            if delta > 0 {
                STATS.record_alloc(delta as usize, Some(new_cls));
                STATS.total_allocs.fetch_sub(1, Ordering::Relaxed);
            } else if delta < 0 {
                STATS.record_dealloc((-delta) as usize);
                STATS.total_deallocs.fetch_sub(1, Ordering::Relaxed);
            }
            (*header).size = size;
            return ptr;
        }
    }
    let new_ptr = alloc_internal(size);
    if !new_ptr.is_null() {
        ptr::copy_nonoverlapping(ptr as *const u8, new_ptr as *mut u8, old_size.min(size));
        free_internal(ptr);
    }
    new_ptr
}

#[no_mangle]
pub unsafe extern "C" fn posix_memalign(
    memptr: *mut *mut c_void,
    alignment: size_t,
    size: size_t,
) -> c_int {
    if alignment <= 16 {
        let p = alloc_internal(size);
        if p.is_null() && size > 0 {
            return libc::ENOMEM;
        }
        *memptr = p;
        return 0;
    }
    type PosixMemalignFn = unsafe extern "C" fn(*mut *mut c_void, size_t, size_t) -> c_int;
    let sym = libc::dlsym(libc::RTLD_NEXT, b"posix_memalign\0".as_ptr() as *const _);
    if !sym.is_null() {
        let real_fn: PosixMemalignFn = std::mem::transmute(sym);
        return real_fn(memptr, alignment, size);
    }
    libc::ENOMEM
}

// reports
extern "C" fn monitor_thread(_: *mut c_void) -> *mut c_void {
    IN_HOOK.with(|h| h.set(true));
    let interval_ms = INTERVAL_MS.load(Ordering::Relaxed);
    let req = libc::timespec {
        tv_sec: (interval_ms / 1000) as libc::time_t,
        tv_nsec: ((interval_ms % 1000) * 1_000_000) as libc::c_long,
    };
    let mut last_allocs = 0;
    let mut last_deallocs = 0;
    while RUNNING.load(Ordering::Relaxed) {
        unsafe {
            libc::nanosleep(&req, ptr::null_mut());
        }
        if !RUNNING.load(Ordering::Relaxed) {
            break;
        }
        let curr = STATS.current_bytes.load(Ordering::Relaxed);
        let allocs = STATS.total_allocs.load(Ordering::Relaxed);
        let deallocs = STATS.total_deallocs.load(Ordering::Relaxed);
        let delta_a = allocs.saturating_sub(last_allocs) as f64;
        let delta_d = deallocs.saturating_sub(last_deallocs) as f64;
        last_allocs = allocs;
        last_deallocs = deallocs;
        let scale = 1000.0 / (interval_ms as f64);
        let a_rate = (delta_a * scale) as usize;
        let d_rate = (delta_d * scale) as usize;
        let mut w = StackWriter::new();
        let _ = writeln!(
            w,
            "[MEM-MON PID:{}] Used: {} KB | Frequency: +{} alloc/s, -{} dealloc/s",
            unsafe { libc::getpid() },
            curr / 1024,
            a_rate,
            d_rate
        );
        w.flush();
    }
    ptr::null_mut()
}

#[used]
#[link_section = ".init_array"]
static INIT: extern "C" fn() = {
    extern "C" fn init_fn() {
        unsafe {
            resolve_symbols();
            parse_env_config();
            START_TIME = Some(Instant::now());
            if !QUIET_MODE.load(Ordering::Relaxed) {
                let mut thread_id: libc::pthread_t = 0;
                libc::pthread_create(&mut thread_id, ptr::null(), monitor_thread, ptr::null_mut());
                libc::pthread_detach(thread_id);
            }
        }
    }
    init_fn
};

#[used]
#[link_section = ".fini_array"]
static FINI: extern "C" fn() = {
    extern "C" fn fini_fn() {
        RUNNING.store(false, Ordering::SeqCst);
        let elapsed = unsafe { START_TIME.map(|t| t.elapsed()).unwrap_or(Duration::ZERO) };
        let total_allocs = STATS.total_allocs.load(Ordering::Relaxed);
        let total_deallocs = STATS.total_deallocs.load(Ordering::Relaxed);
        let curr = STATS.current_bytes.load(Ordering::Relaxed);
        let peak = STATS.peak_bytes.load(Ordering::Relaxed);
        let total_bytes = STATS.total_bytes.load(Ordering::Relaxed);
        let h0 = STATS.class_hits[0].load(Ordering::Relaxed);
        let h1 = STATS.class_hits[1].load(Ordering::Relaxed);
        let h2 = STATS.class_hits[2].load(Ordering::Relaxed);
        let h3 = STATS.class_hits[3].load(Ordering::Relaxed);
        let total_hits = h0 + h1 + h2 + h3;
        let hit_pct = if total_allocs > 0 {
            (total_hits as f64 / total_allocs as f64) * 100.0
        } else {
            0.0
        };
        let mut w = StackWriter::new();
        let _ = writeln!(w, "\n\n *** Final memory report (PID: {})", unsafe { libc::getpid() });
        let _ = writeln!(w, "  Execution time:   {:.2?}", elapsed);
        let _ = writeln!(w, "  Peak memory usage:   {} KB ({} B)", peak / 1024, peak);
        let _ = writeln!(w, "  Total allocated memory:   {} KB", total_bytes / 1024);
        let _ = writeln!(w, "  Number of allocations:   {}", total_allocs);
        let _ = writeln!(w, "  Number of exemptions:   {}", total_deallocs);
        let _ = writeln!(w, "  Pool-optimized:   {} ({:.1}%)", total_hits, hit_pct);
        let _ = writeln!(w, "    Class 64:   {}", h0);
        let _ = writeln!(w, "    Class 256:   {}", h1);
        let _ = writeln!(w, "    Class 512:   {}", h2);
        let _ = writeln!(w, "    Class 1024:   {}", h3);
        let _ = writeln!(w, "  Unreleased residue:   {} B", curr);
        w.flush();
        if LOG_IS_FILE.load(Ordering::Relaxed) {
            let fd = LOG_FD.load(Ordering::Relaxed);
            if fd > 2 {
                unsafe {
                    libc::close(fd);
                }
            }
        }
    }
    fini_fn
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    #[test]
    fn test_size_to_class() {
        assert_eq!(size_to_class(0), Some(0));
        assert_eq!(size_to_class(32), Some(0));
        assert_eq!(size_to_class(64), Some(0));
        assert_eq!(size_to_class(65), Some(1));
        assert_eq!(size_to_class(256), Some(1));
        assert_eq!(size_to_class(300), Some(2));
        assert_eq!(size_to_class(512), Some(2));
        assert_eq!(size_to_class(750), Some(3));
        assert_eq!(size_to_class(1024), Some(3));
        assert_eq!(size_to_class(1025), None);
        assert_eq!(size_to_class(4096), None);
    }

    #[test]
    fn test_parse_bool_cstr() {
        unsafe {
            assert!(parse_bool_cstr(b"1\0".as_ptr() as *const _));
            assert!(parse_bool_cstr(b"true\0".as_ptr() as *const _));
            assert!(parse_bool_cstr(b"YES\0".as_ptr() as *const _));
            
            assert!(!parse_bool_cstr(b"0\0".as_ptr() as *const _));
            assert!(!parse_bool_cstr(b"false\0".as_ptr() as *const _));
            assert!(!parse_bool_cstr(ptr::null()));
        }
    }

    #[test]
    fn test_parse_u64_cstr() {
        unsafe {
            assert_eq!(parse_u64_cstr(b"12345\0".as_ptr() as *const _), Some(12345));
            assert_eq!(parse_u64_cstr(b"0\0".as_ptr() as *const _), None); // function returns None if val == 0
            assert_eq!(parse_u64_cstr(b"abc\0".as_ptr() as *const _), None);
            assert_eq!(parse_u64_cstr(ptr::null()), None);
            
            let empty = CString::new("").unwrap();
            assert_eq!(parse_u64_cstr(empty.as_ptr()), None);

            let zero = CString::new("0").unwrap();
            assert_eq!(parse_u64_cstr(zero.as_ptr()), None);

            let valid = CString::new("250").unwrap();
            assert_eq!(parse_u64_cstr(valid.as_ptr()), Some(250));

            let invalid = CString::new("250ms").unwrap();
            assert_eq!(parse_u64_cstr(invalid.as_ptr()), None);

            let negative = CString::new("-100").unwrap();
            assert_eq!(parse_u64_cstr(negative.as_ptr()), None);
        }
    }
    
    #[test]
    fn test_size_to_class_boundaries() {
        // 1..64
        assert_eq!(size_to_class(1), Some(0));
        assert_eq!(size_to_class(64), Some(0));

        // 65..256
        assert_eq!(size_to_class(65), Some(1));
        assert_eq!(size_to_class(256), Some(1));

        // 257..512
        assert_eq!(size_to_class(257), Some(2));
        assert_eq!(size_to_class(512), Some(2));

        // 513..1024
        assert_eq!(size_to_class(513), Some(3));
        assert_eq!(size_to_class(1024), Some(3));

        // 1024..
        assert_eq!(size_to_class(1025), None);
        assert_eq!(size_to_class(65536), None);
    }

    #[test]
    fn test_stats_peak_and_balance() {
        let stats = Stats::new();

        // alloc 100B : Class1
        stats.record_alloc(100, Some(1));
        assert_eq!(stats.current_bytes.load(Ordering::Relaxed), 100);
        assert_eq!(stats.peak_bytes.load(Ordering::Relaxed), 100);
        assert_eq!(stats.class_hits[1].load(Ordering::Relaxed), 1);

        // alloc more 400B, alignment : Class2, peak 500B
        stats.record_alloc(400, Some(2));
        assert_eq!(stats.current_bytes.load(Ordering::Relaxed), 500);
        assert_eq!(stats.peak_bytes.load(Ordering::Relaxed), 500);

        // free 400B
        stats.record_dealloc(400);
        assert_eq!(stats.current_bytes.load(Ordering::Relaxed), 100);
        assert_eq!(stats.peak_bytes.load(Ordering::Relaxed), 500);

        // free rest 100B
        stats.record_dealloc(100);
        assert_eq!(stats.current_bytes.load(Ordering::Relaxed), 0);
        assert_eq!(stats.total_allocs.load(Ordering::Relaxed), 2);
        assert_eq!(stats.total_deallocs.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn test_stack_writer_truncation_safety() {
        let mut w = StackWriter::new();
        // write more than capacity (2048B)
        for _ in 0..300 {
            let _ = write!(w, "0123456789"); // 3000B
        }
        assert_eq!(w.pos, w.buf.len());
    }

}
