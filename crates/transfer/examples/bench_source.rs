//! Banc de la lecture source chez l'émetteur : lecture par blocs de 4 Mio,
//! hash BLAKE3 du fichier entier et hash de chaque bloc, comme `serve_file`.
//!
//! ```text
//! cargo run --release -p lugus-transfer --example bench_source -- <fichier>
//! ```
//! Mesure chaque étape seule, puis l'enchaînement actuel (tout à la suite)
//! et l'enchaînement en parallèle (lecture et hash dans un fil à part,
//! blocs passés par une file de 2).

use std::io::Read;
use std::time::Instant;

use tokio::io::AsyncReadExt;

const BLOCK: usize = 4 * 1024 * 1024;

fn rate(bytes: u64, start: Instant) -> String {
    let s = start.elapsed().as_secs_f64();
    format!("{:7.0} Mo/s ({:.2} s)", bytes as f64 / s / 1e6, s)
}

fn drop_cache() {
    // Linux, en root : vide le cache disque pour mesurer une vraie lecture.
    let _ = std::process::Command::new("sh")
        .args(["-c", "sync; echo 3 > /proc/sys/vm/drop_caches"])
        .status();
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let path = std::env::args().nth(1).expect("fichier à lire");
    let size = std::fs::metadata(&path)?.len();
    let data = vec![7u8; BLOCK];

    // Hash seul (en mémoire).
    let start = Instant::now();
    let mut full = blake3::Hasher::new();
    for _ in 0..(size / BLOCK as u64) {
        full.update(&data);
    }
    println!("hash du fichier seul       {}", rate(size, start));
    let start = Instant::now();
    for _ in 0..(size / BLOCK as u64) {
        std::hint::black_box(blake3::hash(&data));
    }
    println!("hash des blocs seul        {}", rate(size, start));

    for cold in [true, false] {
        let label = if cold { "cache froid" } else { "cache chaud" };
        if cold {
            drop_cache();
        }
        // Lecture seule.
        let start = Instant::now();
        let mut file = tokio::fs::File::open(&path).await?;
        let mut buf = vec![0u8; BLOCK];
        let mut left = size;
        while left > 0 {
            let n = left.min(BLOCK as u64) as usize;
            file.read_exact(&mut buf[..n]).await?;
            left -= n as u64;
        }
        println!("{label} : lecture seule     {}", rate(size, start));

        // Enchaînement actuel : lire, hacher le fichier, hacher le bloc.
        if cold {
            drop_cache();
        }
        let start = Instant::now();
        let mut file = tokio::fs::File::open(&path).await?;
        let mut full = blake3::Hasher::new();
        let mut left = size;
        while left > 0 {
            let n = left.min(BLOCK as u64) as usize;
            file.read_exact(&mut buf[..n]).await?;
            full.update(&buf[..n]);
            std::hint::black_box(blake3::hash(&buf[..n]));
            left -= n as u64;
        }
        std::hint::black_box(full.finalize());
        println!("{label} : actuel (à la suite) {}", rate(size, start));

        // En parallèle : un fil lit et hache, l'autre consomme.
        if cold {
            drop_cache();
        }
        let start = Instant::now();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(Vec<u8>, blake3::Hash)>(2);
        let p = path.clone();
        let reader = tokio::task::spawn_blocking(move || -> std::io::Result<blake3::Hash> {
            let mut file = std::fs::File::open(&p)?;
            let mut full = blake3::Hasher::new();
            let mut left = size;
            while left > 0 {
                let n = left.min(BLOCK as u64) as usize;
                let mut block = vec![0u8; n];
                file.read_exact(&mut block)?;
                full.update(&block);
                let h = blake3::hash(&block);
                if tx.blocking_send((block, h)).is_err() {
                    break;
                }
                left -= n as u64;
            }
            Ok(full.finalize())
        });
        let mut got = 0u64;
        while let Some((block, _)) = rx.recv().await {
            got += block.len() as u64;
        }
        reader.await??;
        assert_eq!(got, size);
        println!("{label} : en parallèle      {}", rate(size, start));
    }
    Ok(())
}
