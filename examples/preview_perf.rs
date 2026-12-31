//! Reproducible component baseline for synchronous and background thumbnail
//! preview scheduling (`--mode sync` / `--mode async`).
//!
//! Build with `cargo build --release --example preview_perf`, then invoke the
//! executable directly so Cargo output is not mixed into the CSV records.
//! Fixture generation is outside the measured region; document opening and
//! font loading are reported separately. Each row is:
//! `variant,workload,repeat,kind,batch_index,batch_start,batch_len,elapsed_ns,hash`.

use std::path::{Path, PathBuf};
use std::time::Instant;

use lopdf::{dictionary, Document, Object, Stream};
use sparrowpdf::engine::{pdf_io, render};

struct Config {
    variant: String,
    workload: String,
    mode: String,
    pages: u32,
    batch: usize,
    repeat: u32,
    root: PathBuf,
}

fn arg(args: &[String], key: &str) -> Option<String> {
    args.iter()
        .position(|item| item == key)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn config() -> Config {
    let args: Vec<String> = std::env::args().collect();
    Config {
        variant: arg(&args, "--variant").unwrap_or_else(|| "baseline".into()),
        workload: arg(&args, "--workload").unwrap_or_else(|| "scan".into()),
        mode: arg(&args, "--mode").unwrap_or_else(|| "sync".into()),
        pages: arg(&args, "--pages")
            .and_then(|value| value.parse().ok())
            .unwrap_or(24),
        batch: arg(&args, "--batch")
            .and_then(|value| value.parse().ok())
            .unwrap_or(8),
        repeat: arg(&args, "--repeat")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
        root: PathBuf::from(
            arg(&args, "--root").unwrap_or_else(|| "target/tmp/preview-perf".into()),
        ),
    }
}

fn pages_node(doc: &mut Document, count: u32) -> lopdf::ObjectId {
    doc.add_object(dictionary! {
        "Type" => "Pages",
        "Count" => count as i64,
        "Kids" => Object::Array(Vec::new()),
    })
}

fn finish_pdf(mut doc: Document, pages_id: lopdf::ObjectId, kids: Vec<Object>, path: &Path) {
    if let Some(Object::Dictionary(dictionary)) = doc.objects.get_mut(&pages_id) {
        dictionary.set("Kids", Object::Array(kids));
    }
    let catalog = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog);
    doc.max_id = doc.objects.len() as u32;
    doc.save(path).expect("save deterministic PDF fixture");
}

fn make_text_pdf(path: &Path, count: u32) {
    let mut doc = Document::with_version("1.5");
    let pages_id = pages_node(&mut doc, count);
    let font = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    });
    let mut kids = Vec::new();
    for page in 1..=count {
        let mut content = format!("BT /F1 18 Tf 50 770 Td (Page {page}) Tj ET\n");
        for row in 0..120 {
            let x = 30 + (row % 12) * 45;
            let y = 30 + (row / 12) * 65;
            content.push_str(&format!("0.75 g {x} {y} 34 42 re f\n"));
        }
        let stream = doc.add_object(Stream::new(Default::default(), content.into_bytes()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => stream,
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
        });
        kids.push(page_id.into());
    }
    finish_pdf(doc, pages_id, kids, path);
}

fn make_scan_pdf(path: &Path, count: u32) {
    const WIDTH: u32 = 4000;
    const HEIGHT: u32 = 3000;
    let rgb = image::RgbImage::from_fn(WIDTH, HEIGHT, |x, y| {
        image::Rgb([
            ((x / 7 + y / 11) % 256) as u8,
            ((x / 13 + y / 5) % 256) as u8,
            ((x / 3 + y / 17) % 256) as u8,
        ])
    });
    let mut jpeg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpeg, 85)
        .encode(rgb.as_raw(), WIDTH as u16, HEIGHT as u16, jpeg_encoder::ColorType::Rgb)
        .expect("encode deterministic scan fixture");

    let mut doc = Document::with_version("1.5");
    let pages_id = pages_node(&mut doc, count);
    let image_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => WIDTH as i64,
            "Height" => HEIGHT as i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8,
            "Filter" => "DCTDecode",
        },
        jpeg,
    ));
    let mut kids = Vec::new();
    for _ in 0..count {
        let content = doc.add_object(Stream::new(
            Default::default(),
            b"q 612 0 0 792 0 0 cm /Im0 Do Q\n".to_vec(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => content,
            "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => image_id } },
        });
        kids.push(page_id.into());
    }
    finish_pdf(doc, pages_id, kids, path);
}

#[derive(Clone, Copy)]
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xcbf29ce484222325)
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }

    fn page(&mut self, page: u32, pixmap: &sparrowpdf::engine::raster::Pixmap) {
        self.write(&page.to_le_bytes());
        self.write(&pixmap.width.to_le_bytes());
        self.write(&pixmap.height.to_le_bytes());
        self.write(&pixmap.data);
    }
}

fn record(
    config: &Config,
    kind: &str,
    batch_index: usize,
    batch_start: u32,
    batch_len: usize,
    elapsed_ns: u128,
    hash: u64,
) {
    println!(
        "{},{},{},{},{},{},{},{},{:016x}",
        config.variant,
        config.workload,
        config.repeat,
        kind,
        batch_index,
        batch_start,
        batch_len,
        elapsed_ns,
        hash
    );
}

fn hash_batch(
    rendered: &[(u32, sparrowpdf::engine::raster::Pixmap)],
    batch: &[u32],
    all: &mut Fnv,
) -> u64 {
    assert_eq!(rendered.len(), batch.len());
    let mut hash = Fnv::new();
    for ((page, pixmap), expected) in rendered.iter().zip(batch) {
        assert_eq!(page, expected, "preview page order changed");
        hash.page(*page, pixmap);
        all.page(*page, pixmap);
    }
    hash.0
}

fn main() {
    let config = config();
    assert!(config.pages > 0 && config.batch > 0);
    std::fs::create_dir_all(&config.root).expect("create fixture directory");
    let fixture = config
        .root
        .join(format!("{}-{}.pdf", config.workload, config.pages));
    if !fixture.exists() {
        match config.workload.as_str() {
            "scan" => make_scan_pdf(&fixture, config.pages),
            "text" => make_text_pdf(&fixture, config.pages),
            other => panic!("unknown workload: {other}"),
        }
    }

    let started = Instant::now();
    let doc = pdf_io::open_document(&fixture, None).expect("open preview fixture");
    assert_eq!(pdf_io::page_count(&doc), config.pages);
    let open_ns = started.elapsed().as_nanos();
    drop(doc);
    record(&config, "open", 0, 0, 0, open_ns, 0);

    let requested: Vec<u32> = (1..=config.pages).collect();
    let mut all = Fnv::new();
    let total_started = Instant::now();
    let mut ui_total_ns = 0;

    match config.mode.as_str() {
        "sync" => {
            let started = Instant::now();
            let fonts = render::FontSet::system();
            let fonts_ns = started.elapsed().as_nanos();
            record(&config, "fonts", 0, 0, 0, fonts_ns, 0);
            for (batch_index, batch) in requested.chunks(config.batch).enumerate() {
                let started = Instant::now();
                let rendered =
                    render::render_page_thumbnails(&fixture, None, batch, 110.0, &fonts)
                        .expect("render preview batch");
                let elapsed_ns = started.elapsed().as_nanos();
                let hash = hash_batch(&rendered, batch, &mut all);
                record(
                    &config,
                    "batch",
                    batch_index,
                    batch[0],
                    batch.len(),
                    elapsed_ns,
                    hash,
                );
            }
        }
        "async" => {
            let mut worker = None;
            let wake = std::sync::Arc::new((
                std::sync::Mutex::new(0u64),
                std::sync::Condvar::new(),
            ));
            let mut observed_wake = 0;
            for (batch_index, batch) in requested.chunks(config.batch).enumerate() {
                let wall_started = Instant::now();
                let schedule_started = Instant::now();
                if worker.is_none() {
                    let worker_wake = std::sync::Arc::clone(&wake);
                    worker = Some(
                        render::ThumbnailWorker::new(move || {
                            let (lock, condvar) = &*worker_wake;
                            let mut tick = lock.lock().expect("wake lock");
                            *tick += 1;
                            condvar.notify_one();
                        })
                        .expect("spawn preview worker"),
                    );
                }
                let worker = worker.as_ref().expect("worker was initialized");
                worker
                    .start(&fixture, None, batch, 110.0)
                    .expect("queue preview batch");
                let schedule_ns = schedule_started.elapsed().as_nanos();
                let mut poll_total_ns = 0;
                let mut poll_max_ns = 0;
                let result = loop {
                    let poll_started = Instant::now();
                    let result = worker.try_recv();
                    let poll_ns = poll_started.elapsed().as_nanos();
                    poll_total_ns += poll_ns;
                    poll_max_ns = poll_max_ns.max(poll_ns);
                    match result {
                        Ok(done) => break done,
                        Err(std::sync::mpsc::TryRecvError::Empty) => {
                            let (lock, condvar) = &*wake;
                            let mut tick = lock.lock().expect("wake lock");
                            while *tick == observed_wake {
                                tick = condvar.wait(tick).expect("wake wait");
                            }
                            observed_wake = *tick;
                        }
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            panic!("preview worker disconnected")
                        }
                    }
                };
                let rendered = result.expect("render background preview batch");
                let hash = hash_batch(&rendered, batch, &mut all);
                let wall_ns = wall_started.elapsed().as_nanos();
                let ui_ns = schedule_ns + poll_total_ns;
                ui_total_ns += ui_ns;
                record(
                    &config,
                    "batch",
                    batch_index,
                    batch[0],
                    batch.len(),
                    wall_ns,
                    hash,
                );
                record(
                    &config,
                    "ui_batch",
                    batch_index,
                    batch[0],
                    batch.len(),
                    ui_ns,
                    hash,
                );
                record(
                    &config,
                    "poll_max",
                    batch_index,
                    batch[0],
                    batch.len(),
                    poll_max_ns,
                    0,
                );
            }
        }
        other => panic!("unknown mode: {other}"),
    }
    record(
        &config,
        "total",
        0,
        1,
        config.pages as usize,
        total_started.elapsed().as_nanos(),
        all.0,
    );
    if config.mode == "async" {
        record(
            &config,
            "ui_total",
            0,
            1,
            config.pages as usize,
            ui_total_ns,
            all.0,
        );
    }
}
