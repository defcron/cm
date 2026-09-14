//! Benchmarks for cm's local, no-network attachment-handling hot paths:
//! mime-type guessing (both the extension table and shelling out to `file`
//! for magic-byte sniffing) and base64 data-URI encoding. Deliberately
//! nothing here makes an HTTP request of any kind - these are pure/local
//! functions benchmarked against synthetic in-memory or tempdir data, never
//! against a Mirror server, and absolutely never against chatgpt.com. Run
//! with `cargo bench`.

use cm::client::{Attachment, MimeSource, guess_mime_type, guess_mime_type_magic};
use criterion::{BenchmarkId, Criterion, Throughput, black_box, criterion_group, criterion_main};
use std::path::Path;

fn bench_guess_mime_type_by_extension(c: &mut Criterion) {
    let paths = [
        "photo.png",
        "document.pdf",
        "archive.zip",
        "spreadsheet.xlsx",
        "no-extension-at-all",
        "mystery.made-up-extension",
    ];
    let mut group = c.benchmark_group("guess_mime_type");
    for path in paths {
        group.bench_with_input(BenchmarkId::from_parameter(path), &path, |b, path| {
            b.iter(|| guess_mime_type(black_box(Path::new(path))));
        });
    }
    group.finish();
}

fn bench_guess_mime_type_magic(c: &mut Criterion) {
    // Shells out to the real `file` command (see client.rs) - a fixed
    // local tempfile, no network involved. Skipped gracefully if `file`
    // isn't on PATH in whatever environment runs `cargo bench`.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sample.bin");
    std::fs::write(&path, b"just some bytes to sniff, not a real file format").unwrap();

    c.bench_function("guess_mime_type_magic (shell out to `file`)", |b| {
        b.iter(|| guess_mime_type_magic(black_box(&path)));
    });
}

fn bench_attachment_data_url_encoding(c: &mut Criterion) {
    let mut group = c.benchmark_group("attachment_data_url");
    for size_kb in [1usize, 64, 512] {
        let data = vec![0xABu8; size_kb * 1024];
        let attachment = Attachment {
            file_name: "bench.bin".to_string(),
            mime_type: "application/octet-stream".to_string(),
            mime_source: MimeSource::Extension,
            data,
        };
        group.throughput(Throughput::Bytes(attachment.data.len() as u64));
        group.bench_with_input(
            BenchmarkId::from_parameter(format!("{size_kb}KiB")),
            &attachment,
            |b, attachment| {
                b.iter(|| black_box(attachment.data_url()));
            },
        );
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_guess_mime_type_by_extension,
    bench_guess_mime_type_magic,
    bench_attachment_data_url_encoding
);
criterion_main!(benches);
