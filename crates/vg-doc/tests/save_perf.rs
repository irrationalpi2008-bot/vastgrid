//! Release-mode timing of a whole-sheet CSV save through the real backend (ignored by default).
//! `VG_SAVE_ROWS=2000000 cargo test --release -p vg-doc --test save_perf -- --ignored --nocapture`
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vg_core::{NoopNotifier, Notifier, SheetId};
use vg_doc::{DocEvent, Document, JobResult, SaveFormat, SaveScope};

#[test]
#[ignore = "timing harness; run manually in release mode"]
fn save_csv_timing() {
    let rows: u64 = std::env::var("VG_SAVE_ROWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_000_000);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.csv");
    {
        let mut w = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
        writeln!(w, "id,name,amount,a,b,c,d,e").unwrap();
        for i in 0..rows {
            writeln!(
                w,
                "{i},name {},{},x{i},{},y,{},z",
                i % 97,
                (i * 7919) % 1000,
                i % 13,
                i % 7
            )
            .unwrap();
        }
    }
    let size = std::fs::metadata(&path).unwrap().len();
    let notify: Arc<dyn Notifier> = Arc::new(NoopNotifier);
    let mut doc = Document::open(&path, notify).unwrap();
    // One edit forces the streaming save (an unedited CSV is copied byte for byte).
    doc.set_cell(SheetId(0), 0, 1, "edited").unwrap();
    let out = dir.path().join("out.csv");
    let t = Instant::now();
    let id = doc.save(
        &out,
        SaveFormat::Csv {
            delimiter: b',',
            bom: false,
        },
        SaveScope::WholeSheet,
    );
    loop {
        let mut done = false;
        for e in doc.poll() {
            if let DocEvent::JobDone { id: i, result } = e {
                if i == id {
                    assert!(matches!(result, JobResult::Saved(_)), "{result:?}");
                    done = true;
                }
            }
        }
        if done {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    println!(
        "SAVE rows={rows} size={}MB elapsed={:.3}s",
        size >> 20,
        t.elapsed().as_secs_f64()
    );
}

/// Peak resident memory of this process so far, in MB (0 where /proc does not say).
fn peak_mb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            let l = s.lines().find(|l| l.starts_with("VmHWM:"))?;
            l.split_whitespace().nth(1)?.parse::<u64>().ok()
        })
        .unwrap_or(0)
        >> 10
}

/// Save As XLSX of a CSV whose cells are mostly numbers of every shape a save has a format for.
/// `VG_SAVE_ROWS=3000000 cargo test --release -p vg-doc --test save_perf csv_as_xlsx -- --ignored --nocapture`
#[test]
#[ignore = "timing harness; run manually in release mode"]
fn save_csv_as_xlsx_timing() {
    let rows: u64 = std::env::var("VG_SAVE_ROWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_000_000);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.csv");
    {
        let mut w = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
        writeln!(w, "id,name,amount,price,share,zip,date,note").unwrap();
        for i in 0..rows {
            let k = (i * 7919) % 100_000;
            writeln!(
                w,
                "{i},name {},{k},\"${},{:03}.{:02}\",{}.{}%,0{:04},2024-01-{:02},text {}",
                i % 97,
                1 + i % 900,
                k % 1000,
                k % 100,
                k % 100,
                k % 10,
                k % 10_000,
                1 + i % 28,
                i % 13
            )
            .unwrap();
        }
    }
    let mut doc = Document::open(&path, Arc::new(NoopNotifier)).unwrap();
    while !doc.grid(SheetId(0)).shape().rows_exact {
        doc.poll();
        std::thread::sleep(Duration::from_millis(1));
    }
    let before = peak_mb();
    let out = dir.path().join("out.xlsx");
    let t = Instant::now();
    // The view's export: the document does not open the file afterwards, so this is the
    // time and the memory of writing alone.
    let id = doc.save(&out, SaveFormat::Xlsx, SaveScope::CurrentView);
    let result = loop {
        let done = doc.poll().into_iter().find_map(|e| match e {
            DocEvent::JobDone { id: i, result } if i == id => Some(result),
            _ => None,
        });
        if let Some(r) = done {
            break r;
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    assert!(matches!(result, JobResult::Saved(_)), "{result:?}");
    println!(
        "SAVE XLSX rows={rows} elapsed={:.3}s size={}MB peak={before}->{}MB",
        t.elapsed().as_secs_f64(),
        std::fs::metadata(&out).unwrap().len() >> 20,
        peak_mb()
    );
}
