## libmem_opt : Universal Linux Memory Profiler & Slab Allocator

[![License: MIT](https://shields.io)](https://opensource.org)
![AI Assisted](https://shields.io)

libmem_opt is a lightweight, zero-dependency LD_PRELOAD shared library written in Rust that intercepts dynamic memory allocations at runtime. It works out of the box with C (including C++1x/2x), Python, Bash, and any dynamically linked Linux executable without requiring recompilation or source code changes.


### Features

* Real-Time Memory Telemetry: Periodically reports active heap usage (KB) and allocation/deallocation throughput (alloc/s, dealloc/s).
* Multi-Size Thread-Local Slab Caching: Accelerates small and medium allocations (<= 1024 B) using lock-free, per-thread segregated free lists (64B, 256B, 512B, 1024B), reducing libc lock contention and syscall overhead.
* In-Place realloc Optimization: Resizes buffers within the same size class without allocating new memory or copying bytes.
* Full C & C++2x ABI Coverage: Intercepts malloc, free, calloc, realloc, aligned_alloc, posix_memalign, memalign, valloc, and pvalloc.
* Post-Mortem Developer Report: Prints peak memory usage, total bytes allocated, per-class cache hit ratios, aligned allocation counts, and unfreed byte residuals (leak detection) on exit.
* Fork-Safe & Reentrant-Safe: Uses lock-free atomics and stack-allocated I/O (libc::write), making it safe for multi-threaded apps and multi-process Bash/Python pipelines.


### Prerequisites

    OS: Linux (x86_64 or ARM64)
    
    Toolchain: Rust 1.7x & cargo
    
### How It Works

    1. Symbol Interposition: Exports malloc, free, calloc, realloc, and aligned allocation primitives while resolving original libc symbols via dlsym(RTLD_NEXT, ...).

    2. Bootstrap Safety: Uses a 4 KB static arena during initial dynamic linker symbol resolution to handle internal `dlsym` allocations safely.

    3. Intrusive Slab Bins: Freed blocks <= 1024 B store a next pointer directly inside their unused payload, requiring zero extra heap allocations for cache bookkeeping:
        Class 0 (1..64B): Up to 256 cached blocks per thread
        Class 1 (65..256B): Up to 128 cached blocks per thread
        Class 2 (257..512B): Up to 64 cached blocks per thread
        Class 3 (513..1024B): Up to 32 cached blocks per thread
   
    4. Custom Alignment (> 16 B): Over-allocates from libc::malloc, aligns the user pointer to the requested boundary, and stores a 32-byte BlockHeader immediately before the user pointer to track the original raw_ptr for free().


### Compile Release Shared Library

cargo build --release

The compiled library will be located at:

target/release/libmem_opt.so

Running all tests

cargo test


### Configuration

Ensure your Cargo.toml is configured to build a C-compatible dynamic library (cdylib):

    [package]
    name = "mem_opt"
    version = "0.1.0"
    edition = "2021"

    [lib]
    name = "mem_opt"
    crate-type = ["cdylib"]

    [dependencies]
    libc = "0.2"

Customize runtime behavior without rebuilding by setting environment variables:

    MEM_OPT_QUIET
    
        Disables background monitoring and startup/shutdown logs if set to 1, true, or yes. Defailt false.
        
        $ export MEM_OPT_QUIET=1
        
    MEM_OPT_INTERVAL
    
        Sets the periodic monitoring thread interval in milliseconds. Default 1000.
        
        $ export MEM_OPT_INTERVAL=500
        
    MEM_OPT_LOG
    
        Redirects allocator statistics and logs to a specified file path. Default stderr.
        
        $ export MEM_OPT_LOG=/tmp/alloc.log
        
    Example Usage with Environment Variables:
    
        $ MEM_OPT_QUIET=0 MEM_OPT_INTERVAL=2000 LD_PRELOAD=./target/release/libmem_opt.so ./my_application


### Quick Start

Inject libmem_opt.so into any command using LD_PRELOAD:

    Profile and optimize a Python script
    LD_PRELOAD=./target/release/libmem_opt.so python3 -c "data = [str(i) for i in range(100_000)]"

    Profile a C++20 binary or game engine
    LD_PRELOAD=./target/release/libmem_opt.so ./my_cpp20_app

    Profile an entire Bash script (automatically tracks all child processes)
    LD_PRELOAD=./target/release/libmem_opt.so ./my_script.sh

    Sample every 250ms and output to stderr
    MEM_OPT_INTERVAL=250 LD_PRELOAD=./target/release/libmem_opt.so find /usr -name "*.so" > /dev/null

    Quiet mode (final report only) saved to a log file
    MEM_OPT_QUIET=1 MEM_OPT_LOG=/tmp/mem_report.log LD_PRELOAD=./target/release/libmem_opt.so python3 train.py


### An allocation test

Compile the C test program:

        $ gcc test_alloc.c -o test_alloc

Run the test program with LD_PRELOAD pointing to your compiled Rust library:

        $ LD_PRELOAD=./target/release/libmem_opt.so ./test_alloc

Output:

    Starting allocator integration tests...
    All integration tests passed successfully!


    *** Final memory report (PID: 4675)
    Execution time:   112.12µs
    Peak memory usage:   1 KB (1562 B)
    Total allocated memory:   1 KB
    Number of allocations:   6
    Number of exemptions:   4
    Pool-optimized:   2 (33.3%)
        Class 64:   2
        Class 256:   0
        Class 512:   0
        Class 1024:   0
    Unreleased residue:   1312 

### Limitations

    Statically Linked Binaries: Programs compiled without dynamic linking (e.g., standard Go binaries or static musl builds) do not invoke the dynamic linker and ignore LD_PRELOAD.
    
    Direct mmap / Custom Allocators: Applications that bypass libc malloc (e.g., jemalloc, mimalloc, or large NumPy/PyTorch tensor buffers allocated directly via mmap) will only show their libc-backed allocations.

