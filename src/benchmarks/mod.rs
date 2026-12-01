//! Asynchronous Disk and RAM benchmark runners with RAII cleanup, O_DIRECT
//! alignment on Linux, cancellation support, and Sattolo pointer-chasing latency.

use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::fs::{self, File, OpenOptions};
use std::hint::black_box;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct BenchmarkProgress {
    pub percent: f32,
    pub phase: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BenchmarkError {
    Cancelled,
    InvalidConfig(String),
    Io(String),
}

impl std::fmt::Display for BenchmarkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(f, "Benchmark cancelled"),
            Self::InvalidConfig(msg) => write!(f, "Invalid benchmark config: {msg}"),
            Self::Io(msg) => write!(f, "Benchmark I/O error: {msg}"),
        }
    }
}

/// Page-aligned heap buffer (required for Linux `O_DIRECT` and cache-aligned RAM tests).
pub struct AlignedBuffer {
    ptr: *mut u8,
    layout: Layout,
}

unsafe impl Send for AlignedBuffer {}
unsafe impl Sync for AlignedBuffer {}

impl AlignedBuffer {
    pub fn new(size: usize, align: usize) -> Result<Self, BenchmarkError> {
        let align = align.max(8);
        if size == 0 || !align.is_power_of_two() || !size.is_multiple_of(align) {
            return Err(BenchmarkError::InvalidConfig(format!(
                "Buffer size {size} must be a non-zero multiple of alignment {align}"
            )));
        }
        let layout = Layout::from_size_align(size, align)
            .map_err(|e| BenchmarkError::InvalidConfig(e.to_string()))?;
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err(BenchmarkError::Io(format!(
                "Failed to allocate {size} bytes aligned to {align}"
            )));
        }
        Ok(Self { ptr, layout })
    }

    pub fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.layout.size()) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.layout.size()) }
    }

    pub fn as_u64_slice(&self) -> &[u64] {
        unsafe { std::slice::from_raw_parts(self.ptr as *const u64, self.layout.size() / 8) }
    }

    pub fn as_u64_mut_slice(&mut self) -> &mut [u64] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr as *mut u64, self.layout.size() / 8) }
    }
}

impl Drop for AlignedBuffer {
    fn drop(&mut self) {
        unsafe { dealloc(self.ptr, self.layout) };
    }
}

/// Guarantees temporary benchmark file removal even on error, cancel, or panic.
pub struct TempBenchFileGuard {
    path: PathBuf,
}

impl TempBenchFileGuard {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempBenchFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Debug, Clone)]
pub struct DiskBenchmarkConfig {
    pub mount_point: PathBuf,
    pub file_size_mib: u64,
    pub rand_burst_ms: u64,
}

impl Default for DiskBenchmarkConfig {
    fn default() -> Self {
        Self {
            mount_point: std::env::temp_dir(),
            file_size_mib: 512,
            rand_burst_ms: 2000,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DiskBenchmarkResult {
    pub mount_point: String,
    pub file_size_mib: u64,
    pub used_direct_io: bool,
    pub seq_write_mibs: f64,
    pub seq_read_mibs: f64,
    pub rand4k_write_mibs: f64,
    pub rand4k_write_iops: f64,
    pub rand4k_read_mibs: f64,
    pub rand4k_read_iops: f64,
}

fn open_bench_file(path: &Path, try_direct: bool) -> Result<(File, bool), BenchmarkError> {
    #[cfg(target_os = "linux")]
    if try_direct {
        use std::os::unix::fs::OpenOptionsExt;
        if let Ok(file) = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .custom_flags(libc::O_DIRECT)
            .open(path)
        {
            return Ok((file, true));
        }
    }
    let _ = try_direct;
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(|e| BenchmarkError::Io(format!("Cannot create {}: {e}", path.display())))?;
    Ok((file, false))
}

#[inline]
fn xorshift64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

pub fn run_disk_benchmark<F>(
    config: &DiskBenchmarkConfig,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<DiskBenchmarkResult, BenchmarkError>
where
    F: FnMut(BenchmarkProgress),
{
    if config.file_size_mib == 0 {
        return Err(BenchmarkError::InvalidConfig(
            "file_size_mib must be > 0".into(),
        ));
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_name = format!(".voltix-bench-{}-{nanos}.tmp", std::process::id());
    let guard = TempBenchFileGuard::new(config.mount_point.join(file_name));

    const BLOCK_1M: usize = 1024 * 1024;
    const BLOCK_4K: usize = 4096;

    let mut buf_1m = AlignedBuffer::new(BLOCK_1M, BLOCK_4K)?;
    for (i, b) in buf_1m.as_mut_slice().iter_mut().enumerate() {
        *b = ((i.wrapping_mul(31)) ^ 0xA5) as u8;
    }

    let (mut file, mut used_direct) = open_bench_file(guard.path(), true)?;

    // Test a single aligned write when O_DIRECT is active; fall back to buffered+sync_all
    // on filesystems like tmpfs/ZFS that reject O_DIRECT writes with EINVAL.
    if used_direct && file.write_all(buf_1m.as_slice()).is_err() {
        drop(file);
        let (fallback, direct) = open_bench_file(guard.path(), false)?;
        file = fallback;
        used_direct = direct;
    } else if used_direct {
        file.seek(SeekFrom::Start(0))
            .map_err(|e| BenchmarkError::Io(e.to_string()))?;
    }

    let total_blocks = config.file_size_mib as usize;

    // Phase 1: Sequential Write (1 MiB blocks)
    on_progress(BenchmarkProgress {
        percent: 2.0,
        phase: "Disk: Sequential Write (1 MiB)…".into(),
    });
    let t_sw = Instant::now();
    for block in 0..total_blocks {
        if cancel.load(Ordering::Relaxed) {
            return Err(BenchmarkError::Cancelled);
        }
        file.write_all(buf_1m.as_slice())
            .map_err(|e| BenchmarkError::Io(format!("Seq write failed: {e}")))?;
        if block % 16 == 0 {
            on_progress(BenchmarkProgress {
                percent: 2.0 + (block as f32 / total_blocks as f32) * 23.0,
                phase: "Disk: Sequential Write (1 MiB)…".into(),
            });
        }
    }
    if !used_direct {
        file.sync_all()
            .map_err(|e| BenchmarkError::Io(format!("sync_all failed: {e}")))?;
    }
    let sw_secs = t_sw.elapsed().as_secs_f64().max(1e-6);
    let seq_write_mibs = config.file_size_mib as f64 / sw_secs;

    // Phase 2: Sequential Read (1 MiB blocks)
    file.seek(SeekFrom::Start(0))
        .map_err(|e| BenchmarkError::Io(e.to_string()))?;
    let t_sr = Instant::now();
    let mut read_acc = 0u64;
    for block in 0..total_blocks {
        if cancel.load(Ordering::Relaxed) {
            return Err(BenchmarkError::Cancelled);
        }
        file.read_exact(buf_1m.as_mut_slice())
            .map_err(|e| BenchmarkError::Io(format!("Seq read failed: {e}")))?;
        read_acc = read_acc.wrapping_add(buf_1m.as_slice()[0] as u64);
        if block % 16 == 0 {
            on_progress(BenchmarkProgress {
                percent: 25.0 + (block as f32 / total_blocks as f32) * 25.0,
                phase: "Disk: Sequential Read (1 MiB)…".into(),
            });
        }
    }
    black_box(read_acc);
    let sr_secs = t_sr.elapsed().as_secs_f64().max(1e-6);
    let seq_read_mibs = config.file_size_mib as f64 / sr_secs;

    // Phase 3: Random 4K Write burst
    let mut buf_4k = AlignedBuffer::new(BLOCK_4K, BLOCK_4K)?;
    buf_4k.as_mut_slice().fill(0x5A);
    let max_4k_slots = ((config.file_size_mib * BLOCK_1M as u64) / BLOCK_4K as u64).max(1);
    let burst = Duration::from_millis(config.rand_burst_ms.max(100));
    let mut rng = 0xD1B5_4A32_D192_ED03u64;

    on_progress(BenchmarkProgress {
        percent: 52.0,
        phase: "Disk: Random 4K Write…".into(),
    });
    let t_rw = Instant::now();
    let mut rw_ops = 0u64;
    while t_rw.elapsed() < burst {
        if cancel.load(Ordering::Relaxed) {
            return Err(BenchmarkError::Cancelled);
        }
        let slot = xorshift64(&mut rng) % max_4k_slots;
        file.seek(SeekFrom::Start(slot * BLOCK_4K as u64))
            .map_err(|e| BenchmarkError::Io(e.to_string()))?;
        file.write_all(buf_4k.as_slice())
            .map_err(|e| BenchmarkError::Io(format!("Rand 4K write failed: {e}")))?;
        rw_ops += 1;
        if rw_ops.is_multiple_of(256) {
            let frac = (t_rw.elapsed().as_secs_f32() / burst.as_secs_f32()).clamp(0.0, 1.0);
            on_progress(BenchmarkProgress {
                percent: 50.0 + frac * 25.0,
                phase: "Disk: Random 4K Write…".into(),
            });
        }
    }
    if !used_direct {
        file.sync_all()
            .map_err(|e| BenchmarkError::Io(format!("sync_all failed: {e}")))?;
    }
    let rw_secs = t_rw.elapsed().as_secs_f64().max(1e-6);
    let rand4k_write_iops = rw_ops as f64 / rw_secs;
    let rand4k_write_mibs = (rw_ops as f64 * BLOCK_4K as f64) / (1_048_576.0 * rw_secs);

    // Phase 4: Random 4K Read burst
    on_progress(BenchmarkProgress {
        percent: 76.0,
        phase: "Disk: Random 4K Read…".into(),
    });
    let t_rr = Instant::now();
    let mut rr_ops = 0u64;
    let mut rr_acc = 0u64;
    while t_rr.elapsed() < burst {
        if cancel.load(Ordering::Relaxed) {
            return Err(BenchmarkError::Cancelled);
        }
        let slot = xorshift64(&mut rng) % max_4k_slots;
        file.seek(SeekFrom::Start(slot * BLOCK_4K as u64))
            .map_err(|e| BenchmarkError::Io(e.to_string()))?;
        file.read_exact(buf_4k.as_mut_slice())
            .map_err(|e| BenchmarkError::Io(format!("Rand 4K read failed: {e}")))?;
        rr_acc = rr_acc.wrapping_add(buf_4k.as_slice()[0] as u64);
        rr_ops += 1;
        if rr_ops.is_multiple_of(256) {
            let frac = (t_rr.elapsed().as_secs_f32() / burst.as_secs_f32()).clamp(0.0, 1.0);
            on_progress(BenchmarkProgress {
                percent: 75.0 + frac * 24.0,
                phase: "Disk: Random 4K Read…".into(),
            });
        }
    }
    black_box(rr_acc);
    let rr_secs = t_rr.elapsed().as_secs_f64().max(1e-6);
    let rand4k_read_iops = rr_ops as f64 / rr_secs;
    let rand4k_read_mibs = (rr_ops as f64 * BLOCK_4K as f64) / (1_048_576.0 * rr_secs);

    drop(file);
    drop(guard);

    on_progress(BenchmarkProgress {
        percent: 100.0,
        phase: "Disk benchmark complete".into(),
    });

    Ok(DiskBenchmarkResult {
        mount_point: config.mount_point.display().to_string(),
        file_size_mib: config.file_size_mib,
        used_direct_io: used_direct,
        seq_write_mibs,
        seq_read_mibs,
        rand4k_write_mibs,
        rand4k_write_iops,
        rand4k_read_mibs,
        rand4k_read_iops,
    })
}

#[derive(Debug, Clone)]
pub struct RamBenchmarkConfig {
    pub requested_mib: u64,
    pub available_ram_bytes: Option<u64>,
    pub latency_mib: u64,
    pub latency_hops: usize,
    pub threads: usize,
}

impl Default for RamBenchmarkConfig {
    fn default() -> Self {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        Self {
            requested_mib: 512,
            available_ram_bytes: None,
            latency_mib: 128,
            latency_hops: 2_000_000,
            threads,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RamBenchmarkResult {
    pub buffer_mib: u64,
    pub threads: usize,
    pub read_gbs: f64,
    pub write_gbs: f64,
    pub copy_gbs: f64,
    pub latency_ns: f64,
}

/// Clamps requested RAM benchmark buffer safely below available free memory
/// (never allocating more than 40% of available free RAM for a single buffer pair).
pub fn clamp_ram_buffer_bytes(requested_mib: u64, available_ram_bytes: Option<u64>) -> usize {
    let requested = requested_mib.max(4) * 1024 * 1024;
    let clamped = match available_ram_bytes {
        Some(avail) if avail > 0 => {
            // Two buffers (src + dst) are allocated for Copy, so cap each buffer at 25% of free RAM.
            let safe_per_buf = (avail / 4).max(4 * 1024 * 1024);
            requested.min(safe_per_buf)
        }
        _ => requested,
    };
    // Round down to 4096-byte page boundary.
    ((clamped / 4096).max(1) * 4096) as usize
}

/// Generates a single-cycle permutation via Sattolo's algorithm so pointer chasing
/// visits every cache line exactly once without short cycles.
pub fn build_sattolo_cycle(len: usize, seed: u64) -> Vec<usize> {
    let mut cycle: Vec<usize> = (0..len).collect();
    let mut rng = seed.max(1);
    for i in (1..len).rev() {
        let j = (xorshift64(&mut rng) as usize) % i;
        cycle.swap(i, j);
    }
    cycle
}

pub fn run_ram_benchmark<F>(
    config: &RamBenchmarkConfig,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<RamBenchmarkResult, BenchmarkError>
where
    F: FnMut(BenchmarkProgress),
{
    let threads = config.threads.max(1);
    let buf_bytes = clamp_ram_buffer_bytes(config.requested_mib, config.available_ram_bytes);

    on_progress(BenchmarkProgress {
        percent: 5.0,
        phase: "RAM: Allocating aligned buffers…".into(),
    });
    let mut src = AlignedBuffer::new(buf_bytes, 4096)?;
    let mut dst = AlignedBuffer::new(buf_bytes, 4096)?;

    if cancel.load(Ordering::Relaxed) {
        return Err(BenchmarkError::Cancelled);
    }

    // Phase 1: Multi-threaded Sequential Write (GB/s)
    on_progress(BenchmarkProgress {
        percent: 15.0,
        phase: "RAM: Sequential Write…".into(),
    });
    let passes = 2usize;
    let t_write = Instant::now();
    for pass in 0..passes {
        if cancel.load(Ordering::Relaxed) {
            return Err(BenchmarkError::Cancelled);
        }
        let words = src.as_u64_mut_slice();
        let chunk = (words.len() / threads).max(1);
        std::thread::scope(|s| {
            for (tid, slice) in words.chunks_mut(chunk).enumerate() {
                let pattern = 0xA5A5_5A5A_0000_0000u64 ^ ((pass as u64) << 16) ^ (tid as u64);
                s.spawn(move || {
                    for w in slice.iter_mut() {
                        *w = black_box(pattern);
                    }
                    black_box(slice.as_ptr());
                });
            }
        });
    }
    let write_secs = t_write.elapsed().as_secs_f64().max(1e-6);
    let write_gbs = (buf_bytes as f64 * passes as f64) / (1e9 * write_secs);

    // Phase 2: Multi-threaded Sequential Read (GB/s)
    on_progress(BenchmarkProgress {
        percent: 40.0,
        phase: "RAM: Sequential Read…".into(),
    });
    let t_read = Instant::now();
    for _ in 0..passes {
        if cancel.load(Ordering::Relaxed) {
            return Err(BenchmarkError::Cancelled);
        }
        let words = src.as_u64_slice();
        let chunk = (words.len() / threads).max(1);
        std::thread::scope(|s| {
            for slice in words.chunks(chunk) {
                s.spawn(move || {
                    let mut sum = 0u64;
                    for &w in slice {
                        sum = sum.wrapping_add(w);
                    }
                    black_box(sum);
                });
            }
        });
    }
    let read_secs = t_read.elapsed().as_secs_f64().max(1e-6);
    let read_gbs = (buf_bytes as f64 * passes as f64) / (1e9 * read_secs);

    // Phase 3: Multi-threaded Sequential Copy (GB/s, read + write bytes)
    on_progress(BenchmarkProgress {
        percent: 62.0,
        phase: "RAM: Sequential Copy…".into(),
    });
    let t_copy = Instant::now();
    for _ in 0..passes {
        if cancel.load(Ordering::Relaxed) {
            return Err(BenchmarkError::Cancelled);
        }
        let s_bytes = src.as_slice();
        let d_bytes = dst.as_mut_slice();
        let chunk = (s_bytes.len() / threads).max(1);
        std::thread::scope(|s| {
            for (sc, dc) in s_bytes.chunks(chunk).zip(d_bytes.chunks_mut(chunk)) {
                s.spawn(move || {
                    dc.copy_from_slice(sc);
                    black_box(dc[0]);
                });
            }
        });
    }
    let copy_secs = t_copy.elapsed().as_secs_f64().max(1e-6);
    // STREAM Copy counts both read and write traffic (2 * buffer_size).
    let copy_gbs = (2.0 * buf_bytes as f64 * passes as f64) / (1e9 * copy_secs);

    drop(src);
    drop(dst);

    if cancel.load(Ordering::Relaxed) {
        return Err(BenchmarkError::Cancelled);
    }

    // Phase 4: Memory Latency via Sattolo-shuffled pointer-chasing across cache lines
    on_progress(BenchmarkProgress {
        percent: 80.0,
        phase: "RAM: Pointer-chasing Latency…".into(),
    });
    let lat_bytes = clamp_ram_buffer_bytes(config.latency_mib, config.available_ram_bytes);
    const CACHE_LINE_BYTES: usize = 64;
    let stride = (CACHE_LINE_BYTES / std::mem::size_of::<usize>()).max(1);
    let num_lines = (lat_bytes / CACHE_LINE_BYTES).max(16);
    let perm = build_sattolo_cycle(num_lines, 0x9E37_79B9_7F4A_7C15);

    let mut arena = vec![0usize; num_lines * stride];
    for (line_idx, &next_line) in perm.iter().enumerate() {
        arena[line_idx * stride] = next_line * stride;
    }

    let hops = config.latency_hops.max(10_000);
    let t_lat = Instant::now();
    let mut cursor = 0usize;
    let mut step = 0usize;
    while step < hops {
        if step.is_multiple_of(65_536) && cancel.load(Ordering::Relaxed) {
            return Err(BenchmarkError::Cancelled);
        }
        // Unroll 8 dependent loads to reduce loop counter overhead while keeping serial dependency.
        cursor = unsafe { *arena.get_unchecked(cursor) };
        cursor = unsafe { *arena.get_unchecked(cursor) };
        cursor = unsafe { *arena.get_unchecked(cursor) };
        cursor = unsafe { *arena.get_unchecked(cursor) };
        cursor = unsafe { *arena.get_unchecked(cursor) };
        cursor = unsafe { *arena.get_unchecked(cursor) };
        cursor = unsafe { *arena.get_unchecked(cursor) };
        cursor = unsafe { *arena.get_unchecked(cursor) };
        step += 8;
    }
    black_box(cursor);
    let lat_ns = (t_lat.elapsed().as_nanos() as f64) / (step as f64);

    on_progress(BenchmarkProgress {
        percent: 100.0,
        phase: "RAM benchmark complete".into(),
    });

    Ok(RamBenchmarkResult {
        buffer_mib: (buf_bytes / (1024 * 1024)) as u64,
        threads,
        read_gbs,
        write_gbs,
        copy_gbs,
        latency_ns: lat_ns,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sattolo_cycle_visits_every_node_exactly_once() {
        let n = 128;
        let cycle = build_sattolo_cycle(n, 42);
        let mut seen = vec![false; n];
        let mut cur = 0usize;
        for _ in 0..n {
            assert!(!seen[cur], "cycle revisited node {cur} early");
            seen[cur] = true;
            cur = cycle[cur];
        }
        assert_eq!(cur, 0);
        assert!(seen.into_iter().all(|v| v));
    }

    #[test]
    fn clamp_ram_buffer_respects_available_memory() {
        // 512 MiB requested with 1 GiB free -> clamped to 256 MiB per buffer
        let clamped = clamp_ram_buffer_bytes(512, Some(1024 * 1024 * 1024));
        assert_eq!(clamped, 256 * 1024 * 1024);
    }

    #[test]
    fn disk_benchmark_runs_and_cleans_up_temp_file_via_raii() {
        let dir = std::env::temp_dir().join("voltix_test_disk_bench");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cancel = AtomicBool::new(false);
        let res = run_disk_benchmark(
            &DiskBenchmarkConfig {
                mount_point: dir.clone(),
                file_size_mib: 4,
                rand_burst_ms: 120,
            },
            &cancel,
            |_| {},
        )
        .unwrap();
        assert!(res.seq_write_mibs > 0.0 && res.seq_read_mibs > 0.0);
        assert!(res.rand4k_write_iops > 0.0 && res.rand4k_read_iops > 0.0);
        // Verify zero leftover temporary files inside mountpoint.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ram_benchmark_measures_bandwidth_and_latency() {
        let cancel = AtomicBool::new(false);
        let res = run_ram_benchmark(
            &RamBenchmarkConfig {
                requested_mib: 8,
                available_ram_bytes: None,
                latency_mib: 4,
                latency_hops: 20_000,
                threads: 2,
            },
            &cancel,
            |_| {},
        )
        .unwrap();
        assert!(res.read_gbs > 0.0 && res.write_gbs > 0.0 && res.copy_gbs > 0.0);
        assert!(res.latency_ns > 0.0);
    }
}
