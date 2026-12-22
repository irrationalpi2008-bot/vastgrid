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
