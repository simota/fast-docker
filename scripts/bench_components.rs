//! Component benchmark of the actual format/vmproto source selected at compile time.
//!
//! Build one ordinary binary for timing and a second with --cfg bench_alloc for
//! allocation counts. Timings from the allocation build are diagnostic only.
//! Fixtures, parsing, full golden checks and two warmup operations are excluded.
//! Timed loops sample output length/first/last bytes, not full output equality.

pub mod format {
    include!(concat!(env!("FAST_DOCKER_BENCH_SOURCE"), "/src/format.rs"));
}

pub mod vmproto {
    include!(concat!(env!("FAST_DOCKER_BENCH_SOURCE"), "/src/vmproto.rs"));
}

use serde_json::{json, Map, Value};
use std::hint::black_box;
use std::io::{self, Write};
use std::time::Instant;

#[cfg(bench_alloc)]
mod allocation {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    pub struct CountingAllocator;
    static ACTIVE: AtomicBool = AtomicBool::new(false);
    static CALLS: AtomicU64 = AtomicU64::new(0);
    static BYTES: AtomicU64 = AtomicU64::new(0);
    static LIVE: AtomicU64 = AtomicU64::new(0);
    static PEAK: AtomicU64 = AtomicU64::new(0);

    fn allocated(size: usize) {
        CALLS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(size as u64, Ordering::Relaxed);
        let live = LIVE.fetch_add(size as u64, Ordering::Relaxed) + size as u64;
        PEAK.fetch_max(live, Ordering::Relaxed);
    }

    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() && ACTIVE.load(Ordering::Relaxed) {
                allocated(layout.size());
            }
            ptr
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc_zeroed(layout) };
            if !ptr.is_null() && ACTIVE.load(Ordering::Relaxed) {
                allocated(layout.size());
            }
            ptr
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let result = unsafe { System.realloc(ptr, layout, new_size) };
            if !result.is_null() && ACTIVE.load(Ordering::Relaxed) {
                CALLS.fetch_add(1, Ordering::Relaxed);
                BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
                let live = if new_size >= layout.size() {
                    let growth = (new_size - layout.size()) as u64;
                    LIVE.fetch_add(growth, Ordering::Relaxed) + growth
                } else {
                    let shrink = (layout.size() - new_size) as u64;
                    LIVE.fetch_sub(shrink, Ordering::Relaxed) - shrink
                };
                PEAK.fetch_max(live, Ordering::Relaxed);
            }
            result
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            if ACTIVE.load(Ordering::Relaxed) {
                LIVE.fetch_sub(layout.size() as u64, Ordering::Relaxed);
            }
            unsafe { System.dealloc(ptr, layout) };
        }
    }

    pub fn begin() {
        assert!(!ACTIVE.load(Ordering::Relaxed));
        CALLS.store(0, Ordering::Relaxed);
        BYTES.store(0, Ordering::Relaxed);
        LIVE.store(0, Ordering::Relaxed);
        PEAK.store(0, Ordering::Relaxed);
        ACTIVE.store(true, Ordering::SeqCst);
    }

    pub fn end() -> (u64, u64, u64, u64) {
        ACTIVE.store(false, Ordering::SeqCst);
        (
            CALLS.load(Ordering::Relaxed),
            BYTES.load(Ordering::Relaxed),
            PEAK.load(Ordering::Relaxed),
            LIVE.load(Ordering::Relaxed),
        )
    }
}

#[cfg(bench_alloc)]
#[global_allocator]
static ALLOCATOR: allocation::CountingAllocator = allocation::CountingAllocator;

const CASES: &[&str] = &[
    "format_min", "format_typical", "format_large", "format_deep", "format_vars",
    "format_strict", "format_missing", "format_object", "format_root_control",
    "vm_empty", "vm_1", "vm_4096", "vm_32768", "vm_1048576", "vm_resize",
    "vm_signal", "vm_exit", "vm_eof",
];

enum Expected {
    Output(String),
    Error(&'static str),
}

enum Workload {
    Format { value: Value, template: format::Template, expected: Expected },
    Vm { frame: vmproto::Frame, wire: Vec<u8> },
}

#[derive(Default)]
struct Stats {
    checksum: u64,
    output_bytes: u64,
    errors: u64,
    bytes_written: u64,
    write_all_calls: u64,
    write_calls: u64,
    flush_calls: u64,
}

fn output_sample(bytes: &[u8]) -> u64 {
    (bytes.len() as u64).wrapping_mul(1_000_003)
        .wrapping_add(u64::from(bytes.first().copied().unwrap_or(0)) << 8)
        .wrapping_add(u64::from(bytes.last().copied().unwrap_or(0)))
}

// black_box receives the entire slice, so all frame bytes must be materialized.
// Only a constant-size sample is checksummed; full equality is checked preflight.
#[derive(Default)]
struct CountingWriter {
    stats: Stats,
}

impl Write for CountingWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let bytes = black_box(bytes);
        self.stats.write_calls += 1;
        self.stats.bytes_written += bytes.len() as u64;
        self.stats.checksum = self.stats.checksum.wrapping_add(output_sample(bytes));
        Ok(bytes.len())
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stats.write_all_calls += 1;
        let written = self.write(bytes)?;
        debug_assert_eq!(written, bytes.len());
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stats.flush_calls += 1;
        Ok(())
    }
}

#[derive(Default)]
struct RecordingWriter {
    bytes: Vec<u8>,
    write_calls: u64,
    write_all_calls: u64,
    flush_calls: u64,
}

impl Write for RecordingWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.write_calls += 1;
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.write_all_calls += 1;
        self.write(bytes).map(|_| ())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_calls += 1;
        Ok(())
    }
}

fn inspect_fixture(count: usize) -> Value {
    let env: Vec<String> = (0..count).map(|i| format!("KEY{i:05}=value{i:05}")).collect();
    let labels: Map<String, Value> = (0..count).map(|i| (format!("label{i:05}"), Value::String(format!("value{i:05}")))).collect();
    json!({
        "Name": "/web",
        "State": {"Pid": 42, "Status": "running"},
        "Config": {"Env": env, "Labels": labels},
        "NetworkSettings": {"Networks": {"bridge": {"IPAddress": "172.17.0.2"}}}
    })
}

// Independent literal construction: this expected string does not use Template,
// lookup, to_text or serde_json serialization of the input fixture.
fn expected_config(count: usize) -> String {
    let mut expected = String::from("{\"Env\":[");
    for i in 0..count {
        if i != 0 { expected.push(','); }
        expected.push_str(&format!("\"KEY{i:05}=value{i:05}\""));
    }
    expected.push_str("],\"Labels\":{");
    for i in 0..count {
        if i != 0 { expected.push(','); }
        expected.push_str(&format!("\"label{i:05}\":\"value{i:05}\""));
    }
    expected.push_str("}}");
    expected
}

fn format_workload(case: &str) -> Workload {
    let (value, source, expected, strict) = match case {
        "format_min" => (json!({"Pid": 42}), "{{.Pid}}".to_string(), Expected::Output("42".into()), false),
        "format_typical" => (inspect_fixture(100), "{{.State.Pid}}".into(), Expected::Output("42".into()), false),
        "format_large" => (inspect_fixture(10_000), "{{.State.Pid}}".into(), Expected::Output("42".into()), false),
        "format_deep" => {
            let mut value = json!({"Pid": 42});
            for _ in 0..32 {
                value = Value::Object(Map::from_iter([("Child".into(), value)]));
            }
            (value, format!("{{{{.{}Pid}}}}", "Child.".repeat(32)), Expected::Output("42".into()), false)
        }
        "format_vars" => (inspect_fixture(100), "{{$state := .State}}{{$state.Pid}}|{{$.Name}}".into(), Expected::Output("42|/web".into()), false),
        "format_strict" => (inspect_fixture(100), "{{.State.Pid}}".into(), Expected::Output("42".into()), true),
        "format_missing" => (inspect_fixture(100), "{{.State.Missing}}".into(), Expected::Error("template: :1:8: executing \"\" at <.State.Missing>: map has no entry for key \"Missing\""), true),
        "format_object" => (inspect_fixture(100), "{{json .Config}}".into(), Expected::Output(expected_config(100)), false),
        // Dot itself takes the unchanged eval_arg branch, providing a noise control.
        "format_root_control" => (json!(42), "{{.}}".into(), Expected::Output("42".into()), false),
        _ => unreachable!("validated format case"),
    };
    let template = format::Template::new(&source).expect("fixture template parses");
    let template = if strict { template.missing_key_error() } else { template };
    Workload::Format { value, template, expected }
}

fn vm_workload(case: &str) -> Workload {
    let (frame, wire) = match case {
        "vm_resize" => (vmproto::Frame::Resize(24, 80), vec![4, 0, 0, 0, 4, 0, 24, 0, 80]),
        "vm_signal" => (vmproto::Frame::Signal(15), vec![5, 0, 0, 0, 4, 0, 0, 0, 15]),
        "vm_exit" => (vmproto::Frame::Exit(-1), vec![6, 0, 0, 0, 4, 255, 255, 255, 255]),
        "vm_eof" => (vmproto::Frame::StdinEof, vec![1, 0, 0, 0, 0]),
        _ => {
            let (length, kind) = match case {
                "vm_empty" => (0usize, 0u8),
                "vm_1" => (1, 0),
                "vm_4096" => (4096, 2),
                "vm_32768" => (32_768, 3),
                "vm_1048576" => (1_048_576, 2),
                _ => unreachable!("validated VM case"),
            };
            let payload: Vec<u8> = (0..length).map(|i| ((i * 31 + 17) % 251) as u8).collect();
            let mut wire = vec![kind, ((length >> 24) & 255) as u8, ((length >> 16) & 255) as u8, ((length >> 8) & 255) as u8, (length & 255) as u8];
            wire.extend((0..length).map(|i| ((i * 31 + 17) % 251) as u8));
            let frame = match kind {
                0 => vmproto::Frame::Stdin(payload),
                2 => vmproto::Frame::Stdout(payload),
                3 => vmproto::Frame::Stderr(payload),
                _ => unreachable!(),
            };
            (frame, wire)
        }
    };
    Workload::Vm { frame, wire }
}

fn preflight(workload: &Workload) {
    match workload {
        Workload::Format { value, template, expected } => {
            let actual = template.render(value);
            match expected {
                Expected::Output(output) => assert_eq!(actual.expect("successful golden output"), *output),
                Expected::Error(error) => assert_eq!(actual.expect_err("expected missing-key error").to_string(), *error),
            }
        }
        Workload::Vm { frame, wire } => {
            let mut writer = RecordingWriter::default();
            vmproto::write_frame(&mut writer, frame).expect("golden frame write");
            assert_eq!(writer.bytes, *wire, "wire format differs from independent literal bytes");
            assert_eq!((writer.write_all_calls, writer.write_calls, writer.flush_calls), (1, 1, 1));
        }
    }
}

fn run(workload: &Workload, iterations: u64) -> Stats {
    match workload {
        Workload::Format { value, template, .. } => {
            let mut stats = Stats::default();
            for _ in 0..iterations {
                let result = black_box(template).render(black_box(value));
                match result {
                    Ok(output) => {
                        let bytes = black_box(output.as_bytes());
                        stats.output_bytes += bytes.len() as u64;
                        stats.checksum = stats.checksum.wrapping_add(output_sample(bytes));
                        drop(black_box(output));
                    }
                    Err(error) => {
                        stats.errors += 1;
                        stats.checksum = stats.checksum.wrapping_add(0x455252);
                        // render's error construction is timed; an additional
                        // error.to_string() belongs only to the golden check.
                        drop(black_box(error));
                    }
                }
            }
            stats
        }
        Workload::Vm { frame, .. } => {
            let mut writer = CountingWriter::default();
            for _ in 0..iterations {
                vmproto::write_frame(black_box(&mut writer), black_box(frame)).expect("frame write");
            }
            writer.stats.output_bytes = writer.stats.bytes_written;
            writer.stats
        }
    }
}

fn check_stats(workload: &Workload, stats: &Stats, iterations: u64) {
    match workload {
        Workload::Format { expected, .. } => match expected {
            Expected::Output(output) => {
                assert_eq!(stats.errors, 0);
                assert_eq!(stats.output_bytes, iterations.checked_mul(output.len() as u64).unwrap());
                assert_eq!(stats.checksum, output_sample(output.as_bytes()).wrapping_mul(iterations));
            }
            Expected::Error(_) => {
                assert_eq!(stats.errors, iterations);
                assert_eq!(stats.output_bytes, 0);
                assert_eq!(stats.checksum, 0x455252u64.wrapping_mul(iterations));
            }
        },
        Workload::Vm { wire, .. } => {
            assert_eq!((stats.write_all_calls, stats.write_calls, stats.flush_calls), (iterations, iterations, iterations));
            assert_eq!(stats.bytes_written, iterations.checked_mul(wire.len() as u64).unwrap());
            assert_eq!(stats.checksum, output_sample(wire).wrapping_mul(iterations));
        }
    }
}

fn cpu_time_ns() -> u64 {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    let result = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, time.as_mut_ptr()) };
    assert_eq!(result, 0, "CLOCK_PROCESS_CPUTIME_ID unavailable");
    let time = unsafe { time.assume_init() };
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

fn process_memory_kib() -> (Option<u64>, Option<u64>) {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else { return (None, None) };
    let field = |name| status.lines().find_map(|line| line.strip_prefix(name).and_then(|rest| rest.split_whitespace().next()).and_then(|value| value.parse::<u64>().ok()));
    (field("VmRSS:"), field("VmHWM:"))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 2 && args[1] == "--list" {
        println!("{}", serde_json::to_string(CASES).unwrap());
        return;
    }
    if args.len() != 3 || !CASES.contains(&args[1].as_str()) {
        eprintln!("usage: bench_components --list | CASE ITERATIONS");
        std::process::exit(2);
    }
    let iterations = match args[2].parse::<u64>() {
        Ok(n) if n > 0 => n,
        _ => {
            eprintln!("ITERATIONS must be a positive integer");
            std::process::exit(2);
        }
    };
    let case = args[1].as_str();
    let workload = if case.starts_with("format_") { format_workload(case) } else { vm_workload(case) };
    preflight(&workload);
    let warmup = run(&workload, 2);
    check_stats(&workload, &warmup, 2);
    black_box(warmup);

    let cpu_start = cpu_time_ns();
    let wall_start = Instant::now();
    #[cfg(bench_alloc)]
    allocation::begin();
    let stats = black_box(run(black_box(&workload), iterations));
    #[cfg(bench_alloc)]
    let allocation_stats = allocation::end();
    let wall_ns = wall_start.elapsed().as_nanos() as u64;
    let cpu_ns = cpu_time_ns() - cpu_start;

    check_stats(&workload, &stats, iterations);
    #[cfg(bench_alloc)]
    assert_eq!(allocation_stats.3, 0, "per-operation allocations must be released before tracking ends");
    let (rss_kib, hwm_kib) = process_memory_kib();
    let result = json!({
        "case": case,
        "iterations": iterations,
        "wall_ns": wall_ns,
        "cpu_ns": cpu_ns,
        "units": iterations,
        "checksum": stats.checksum,
        "output_bytes": stats.output_bytes,
        "errors": stats.errors,
        "bytes_written": stats.bytes_written,
        "write_all_calls": stats.write_all_calls,
        "write_calls": stats.write_calls,
        "flush_calls": stats.flush_calls,
        "rss_kib": rss_kib,
        "hwm_kib": hwm_kib,
        "allocator_instrumented": cfg!(bench_alloc),
        "warmup_iterations": 2,
        "full_comparison_in_timed_loop": false,
        "extra_error_to_string_in_timed_loop": false,
        "units_description": "completed render calls or frame writes",
    });
    #[cfg(bench_alloc)]
    let result = {
        let mut result = result;
        result["allocation_calls"] = json!(allocation_stats.0);
        result["allocated_bytes"] = json!(allocation_stats.1);
        result["peak_live_bytes"] = json!(allocation_stats.2);
        result["end_live_bytes"] = json!(allocation_stats.3);
        result
    };
    println!("{}", result);
}
