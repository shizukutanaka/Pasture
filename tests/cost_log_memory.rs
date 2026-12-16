//! Memory-shape regression test for cost-log iteration.
//!
//! This integration test gets its own test binary, so a counting global
//! allocator can measure live bytes without interference from the unit-test
//! binary. The fixture is deliberately large enough that materialising every
//! `LoggedRecord` would dominate these bounds; folding the iterator must not.

use pasture::cost::{read_log, CostRecord};
use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};

struct TrackingAllocator;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);

fn note_peak(live: usize) {
    let mut peak = PEAK_BYTES.load(Ordering::Relaxed);
    while live > peak {
        match PEAK_BYTES.compare_exchange_weak(peak, live, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(observed) => peak = observed,
        }
    }
}

unsafe impl GlobalAlloc for TrackingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc(layout);
        if !ptr.is_null() {
            let live = LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            note_peak(live);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: TrackingAllocator = TrackingAllocator;

fn write_fixture(path: &std::path::Path, records: usize) {
    let line = CostRecord {
        ts_secs: 1_700_000_000,
        route: "cloud",
        model: "memory-probe".to_string(),
        prompt_tokens: 17,
        completion_tokens: 3,
        cost_usd: 0.001,
        logprob: Some(-0.25),
    }
    .to_jsonl()
        + "\n";
    let mut file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    for _ in 0..records {
        file.write_all(line.as_bytes()).unwrap();
    }
    file.flush().unwrap();
}

fn collect_fixture_peak(path: &std::path::Path) -> (usize, usize) {
    let baseline = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_BYTES.store(baseline, Ordering::Relaxed);
    let records = read_log(path.to_str().unwrap())
        .unwrap()
        .collect::<std::io::Result<Vec<_>>>()
        .unwrap();
    let peak_delta = PEAK_BYTES.load(Ordering::Relaxed) - baseline;
    (records.len(), peak_delta)
}

fn fold_fixture(path: &std::path::Path) -> (u64, u64, usize) {
    let baseline = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_BYTES.store(baseline, Ordering::Relaxed);
    let mut count = 0_u64;
    let mut prompt_tokens = 0_u64;
    for record in read_log(path.to_str().unwrap()).unwrap() {
        let record = record.unwrap();
        count += 1;
        prompt_tokens += record.prompt_tokens;
    }
    let peak_delta = PEAK_BYTES.load(Ordering::Relaxed) - baseline;
    (count, prompt_tokens, peak_delta)
}

#[test]
fn folding_a_large_cost_log_does_not_allocate_per_record() {
    let unique = format!("pasture-cost-memory-{}", std::process::id());
    let small_path = std::env::temp_dir().join(format!("{unique}-small.jsonl"));
    let large_path = std::env::temp_dir().join(format!("{unique}-large.jsonl"));
    let _ = std::fs::remove_file(&small_path);
    let _ = std::fs::remove_file(&large_path);
    write_fixture(&small_path, 100);
    write_fixture(&large_path, 20_000);

    // Warm parser and allocator reuse before either measurement.
    assert_eq!(fold_fixture(&small_path).0, 100);
    let (small_count, small_tokens, small_peak) = fold_fixture(&small_path);
    let (large_count, large_tokens, large_peak) = fold_fixture(&large_path);

    assert_eq!((small_count, small_tokens), (100, 1_700));
    assert_eq!((large_count, large_tokens), (20_000, 340_000));
    assert!(
        large_peak <= small_peak + 4_096,
        "peak live bytes must not grow with record count: small={small_peak} large={large_peak}"
    );
    assert!(
        large_peak < 128 * 1024,
        "20,000 records must fold in bounded memory, got {large_peak} bytes"
    );
    let (collected_count, collected_peak) = collect_fixture_peak(&large_path);
    assert_eq!(collected_count, 20_000);
    assert!(
        collected_peak > 512 * 1024,
        "the materialising control must prove the allocator measurement has teeth, got {collected_peak} bytes"
    );
    eprintln!(
        "cost-log peak live bytes: fold small={small_peak}, fold large={large_peak}, collected large={collected_peak}"
    );

    let _ = std::fs::remove_file(&small_path);
    let _ = std::fs::remove_file(&large_path);
}
