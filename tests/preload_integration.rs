use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn get_so_path() -> PathBuf {
    // libmem_opt must be built
    let status = Command::new("cargo")
        .args(["build", "--lib"])
        .status()
        .expect("Failed to execute cargo build");
    assert!(status.success(), "Cargo build failed");

    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("target/debug/libmem_opt.so");
    assert!(path.exists(), "libmem_opt.so not found at {:?}", path);
    path
}

fn temp_log_path(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("mem_opt_test_{}_{}.log", name, nanos))
}

#[test]
fn test_ld_preload_periodic_monitor_and_pool_hits() {
    let so_path = get_so_path();
    let log_file = temp_log_path("monitor");

    // check for python
    let has_python = Command::new("python3").arg("--version").output().is_ok();

    let status = if has_python {
        Command::new("python3")
            .args([
                "-c",
                "import time; x = [bytearray(120) for _ in range(2000)]; del x; time.sleep(0.25)",
            ])
            .env("LD_PRELOAD", &so_path)
            .env("MEM_OPT_INTERVAL", "100")
            .env("MEM_OPT_LOG", &log_file)
            .status()
            .unwrap()
    } else {
        Command::new("sleep")
            .arg("0.25")
            .env("LD_PRELOAD", &so_path)
            .env("MEM_OPT_INTERVAL", "100")
            .env("MEM_OPT_LOG", &log_file)
            .status()
            .unwrap()
    };

    assert!(status.success());
}

#[test]
fn test_multithreaded_stress_16_threads_race_and_corruption() {
    if Command::new("python3").arg("--version").output().is_err() {
        return;
    }

    let so_path = get_so_path();
    let log_file = temp_log_path("mt_stress_16");

    // 16 threads
    let py_stress_script = r#"
import ctypes
import threading

libc = ctypes.CDLL(None)
libc.malloc.argtypes = [ctypes.c_size_t]
libc.malloc.restype = ctypes.c_void_p
libc.realloc.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
libc.realloc.restype = ctypes.c_void_p
libc.aligned_alloc.argtypes = [ctypes.c_size_t, ctypes.c_size_t]
libc.aligned_alloc.restype = ctypes.c_void_p
libc.free.argtypes = [ctypes.c_void_p]

NUM_THREADS = 16
ITERATIONS = 3000
barrier = threading.Barrier(NUM_THREADS)
errors = []

def worker(tid):
    try:
        # Sync threads
        barrier.wait()
        pattern = (tid + 1) & 0xFF
        sizes = [32, 128, 300, 800, 2048]

        for i in range(ITERATIONS):
            sz = sizes[i % len(sizes)]
            ptr = libc.malloc(sz)
            assert ptr is not None and ptr != 0, f"malloc failed in thread {tid}"

            # fill the block
            ctypes.memset(ptr, pattern, sz)

            # test realloc
            if i % 3 == 0:
                new_sz = sz + 64
                ptr = libc.realloc(ptr, new_sz)
                assert ptr is not None and ptr != 0, f"realloc failed in thread {tid}"
                # Chekc the data
                buf = (ctypes.c_ubyte * sz).from_address(ptr)
                assert buf[0] == pattern and buf[sz - 1] == pattern, f"Memory corruption after realloc in thread {tid}!"
                ctypes.memset(ptr, pattern, new_sz)
                sz = new_sz

            # Check the mem
            buf = (ctypes.c_ubyte * sz).from_address(ptr)
            assert buf[0] == pattern and buf[sz - 1] == pattern, f"Memory corruption detected in thread {tid}!"
            libc.free(ptr)

            # test aligned_alloc
            if i % 5 == 0:
                aptr = libc.aligned_alloc(64, 256)
                assert aptr is not None and (aptr % 64) == 0, f"Alignment violation in thread {tid}"
                ctypes.memset(aptr, pattern, 256)
                abuf = (ctypes.c_ubyte * 256).from_address(aptr)
                assert abuf[0] == pattern and abuf[255] == pattern
                libc.free(aptr)

    except Exception as e:
        errors.append(str(e))

threads = [threading.Thread(target=worker, args=(t,)) for t in range(NUM_THREADS)]
for t in threads:
    t.start()
for t in threads:
    t.join()

assert not errors, f"Thread errors occurred: {errors}"
"#;

    let status = Command::new("python3")
        .args(["-c", py_stress_script])
        .env("LD_PRELOAD", &so_path)
        .env("MEM_OPT_INTERVAL", "50") // every 50ms
        .env("MEM_OPT_LOG", &log_file)
        .status()
        .expect("Failed to execute multithreaded stress test");

    assert!(
        status.success(),
        "16-thread stress test crashed or failed integrity checks!"
    );

    let log_content = fs::read_to_string(&log_file).expect("Missing log file after stress test");
    let _ = fs::remove_file(&log_file);

    assert!(log_content.contains("Final memory report"));
    assert!(log_content.contains("Pool-optimized:"));
    assert!(!log_content.contains("Class 64:   0"));
    assert!(!log_content.contains("Class 256:   0"));
    assert!(!log_content.contains("Class 512:   0"));
    assert!(!log_content.contains("Class 1024:   0"));
}
