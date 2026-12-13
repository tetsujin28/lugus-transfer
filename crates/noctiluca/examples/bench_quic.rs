//! Banc de mesure du débit QUIC de Lugus, avec un aller-retour simulé.
//!
//! Deux endpoints iroh sur cette machine, reliés par un relais UDP qui retarde
//! chaque paquet de la moitié de l'aller-retour dans chaque sens. L'émetteur
//! écrit sur `--streams` flux en parallèle (comme Lugus, un flux par fichier),
//! par blocs de 4 Mio ; le destinataire lit tout et mesure le débit.
//!
//! ```text
//! cargo run --release -p lugus-noctiluca --example bench_quic -- \
//!     --rtt 30 --streams 1 --mb 400 [--config defaut|lugus]
//! ```
//!
//! `--config defaut` : réglages QUIC par défaut d'iroh (Lugus jusqu'en 0.3) ;
//! `--config lugus` : ceux de `lugus_noctiluca::transport_config`.
//! Le chemin utilisé et son aller-retour mesuré sont affichés : si le chemin
//! n'est pas le relais simulé, la mesure ne vaut rien (voir `endpoint` pour
//! bloquer le raccourci direct).

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use iroh::endpoint::{presets, QuicTransportConfig};
use iroh::{Endpoint, EndpointAddr, RelayMode, SecretKey};
use tokio::net::UdpSocket;

const ALPN: &[u8] = b"lugus-bench/1";
const BLOCK: usize = 4 * 1024 * 1024;

struct Args {
    rtt_ms: u64,
    streams: usize,
    mb: u64,
    tuned: bool,
}

fn args() -> Result<Args> {
    let mut out = Args {
        rtt_ms: 30,
        streams: 1,
        mb: 400,
        tuned: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || {
            it.next()
                .ok_or_else(|| anyhow!("valeur manquante après {arg}"))
        };
        match arg.as_str() {
            "--rtt" => out.rtt_ms = value()?.parse()?,
            "--streams" => out.streams = value()?.parse()?,
            "--mb" => out.mb = value()?.parse()?,
            "--config" => {
                out.tuned = match value()?.as_str() {
                    "defaut" => false,
                    "lugus" => true,
                    other => bail!("configuration inconnue : {other}"),
                }
            }
            other => bail!("option inconnue : {other}"),
        }
    }
    Ok(out)
}

fn config(tuned: bool) -> QuicTransportConfig {
    if tuned {
        lugus_noctiluca::transport_config()
    } else {
        QuicTransportConfig::default()
    }
}

/// `bind` : `127.0.0.3:0` pour l'émetteur, `127.0.0.2:0` pour le destinataire.
/// Pour qu'iroh ne trouve pas de raccourci direct, le trafic entre ces deux
/// adresses doit être bloqué (Linux, en root) :
///
/// ```text
/// iptables -A OUTPUT -p udp -s 127.0.0.2 -d 127.0.0.3 -j DROP
/// iptables -A OUTPUT -p udp -s 127.0.0.3 -d 127.0.0.2 -j DROP
/// ```
async fn endpoint(tuned: bool, bind: &str) -> Result<Endpoint> {
    Endpoint::builder(presets::Minimal)
        .secret_key(SecretKey::generate())
        .alpns(vec![ALPN.to_vec()])
        .relay_mode(RelayMode::Disabled)
        .transport_config(config(tuned))
        .clear_ip_transports()
        .bind_addr(bind)
        .map_err(|e| anyhow!("{e}"))?
        .bind()
        .await
        .map_err(|e| anyhow!("{e}"))
}

/// Relais UDP : ce qui arrive sur `front` (côté destinataire) repart vers
/// `server` après `delay`, et inversement.
async fn delay_proxy(server: SocketAddr, delay: Duration) -> Result<SocketAddr> {
    let front = Arc::new(UdpSocket::bind("127.0.0.5:0").await?);
    let back = Arc::new(UdpSocket::bind("127.0.0.4:0").await?);
    let client: Arc<OnceLock<SocketAddr>> = Arc::new(OnceLock::new());
    let addr = front.local_addr()?;

    // Chaque sens : une file de paquets datés, vidée par une tâche qui attend
    // l'échéance de chacun (le retard est constant, l'ordre est gardé).
    let (to_server, mut to_server_rx) =
        tokio::sync::mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    let (to_client, mut to_client_rx) =
        tokio::sync::mpsc::unbounded_channel::<(Instant, Vec<u8>)>();

    {
        let front = front.clone();
        let client = client.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65_536];
            while let Ok((n, from)) = front.recv_from(&mut buf).await {
                let _ = client.set(from);
                let _ = to_server.send((Instant::now() + delay, buf[..n].to_vec()));
            }
        });
    }
    {
        let back = back.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65_536];
            while let Ok((n, _)) = back.recv_from(&mut buf).await {
                let _ = to_client.send((Instant::now() + delay, buf[..n].to_vec()));
            }
        });
    }
    {
        let back = back.clone();
        tokio::spawn(async move {
            let mut queue = VecDeque::new();
            while let Some(item) = to_server_rx.recv().await {
                queue.push_back(item);
                while let Ok(more) = to_server_rx.try_recv() {
                    queue.push_back(more);
                }
                while let Some((due, packet)) = queue.pop_front() {
                    if due > Instant::now() {
                        tokio::time::sleep_until(due.into()).await;
                    }
                    let _ = back.send_to(&packet, server).await;
                    while let Ok(more) = to_server_rx.try_recv() {
                        queue.push_back(more);
                    }
                }
            }
        });
    }
    {
        let front = front.clone();
        tokio::spawn(async move {
            let mut queue = VecDeque::new();
            while let Some(item) = to_client_rx.recv().await {
                queue.push_back(item);
                while let Ok(more) = to_client_rx.try_recv() {
                    queue.push_back(more);
                }
                while let Some((due, packet)) = queue.pop_front() {
                    if due > Instant::now() {
                        tokio::time::sleep_until(due.into()).await;
                    }
                    if let Some(to) = client.get() {
                        let _ = front.send_to(&packet, *to).await;
                    }
                    while let Ok(more) = to_client_rx.try_recv() {
                        queue.push_back(more);
                    }
                }
            }
        });
    }
    Ok(addr)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = args()?;
    let per_stream = args.mb * 1_000_000 / args.streams as u64;

    // Émetteur : accepte la connexion, et sur chaque flux ouvert par le
    // destinataire écrit `per_stream` octets par blocs de 4 Mio.
    let sender = endpoint(args.tuned, "127.0.0.3:0").await?;
    let sender_addr = *sender.bound_sockets().first().context("aucun socket lié")?;
    let serve = {
        let sender = sender.clone();
        tokio::spawn(async move {
            let conn = sender
                .accept()
                .await
                .context("pas de connexion")?
                .await
                .map_err(|e| anyhow!("{e}"))?;
            let mut tasks = Vec::new();
            for _ in 0..args.streams {
                let (mut send, mut recv) = conn.accept_bi().await.map_err(|e| anyhow!("{e}"))?;
                tasks.push(tokio::spawn(async move {
                    let mut hello = [0u8; 1];
                    recv.read_exact(&mut hello)
                        .await
                        .map_err(|e| anyhow!("{e}"))?;
                    let block = vec![7u8; BLOCK];
                    let mut left = per_stream;
                    while left > 0 {
                        let n = left.min(BLOCK as u64) as usize;
                        send.write_all(&block[..n])
                            .await
                            .map_err(|e| anyhow!("{e}"))?;
                        left -= n as u64;
                    }
                    send.finish().map_err(|e| anyhow!("{e}"))?;
                    let _ = send.stopped().await;
                    Ok::<(), anyhow::Error>(())
                }));
            }
            for task in tasks {
                task.await??;
            }
            Ok::<_, anyhow::Error>(conn)
        })
    };

    let proxy = delay_proxy(sender_addr, Duration::from_millis(args.rtt_ms / 2)).await?;
    let receiver = endpoint(args.tuned, "127.0.0.2:0").await?;
    let target = EndpointAddr::new(sender.id()).with_ip_addr(proxy);
    let conn = receiver
        .connect(target, ALPN)
        .await
        .map_err(|e| anyhow!("{e}"))?;

    // Mise en route, puis mesure sur tout le transfert.
    let start = Instant::now();
    let mut readers = Vec::new();
    for _ in 0..args.streams {
        let (mut send, mut recv) = conn.open_bi().await.map_err(|e| anyhow!("{e}"))?;
        send.write_all(&[1]).await.map_err(|e| anyhow!("{e}"))?;
        send.finish().map_err(|e| anyhow!("{e}"))?;
        readers.push(tokio::spawn(async move {
            let mut buf = vec![0u8; BLOCK];
            let mut total = 0u64;
            loop {
                match recv.read(&mut buf).await.map_err(|e| anyhow!("{e}"))? {
                    Some(n) => total += n as u64,
                    None => break,
                }
            }
            Ok::<u64, anyhow::Error>(total)
        }));
    }
    let mut total = 0u64;
    for reader in readers {
        total += reader.await??;
    }
    let seconds = start.elapsed().as_secs_f64();

    let paths = conn.paths();
    let selected = paths.iter().find(|p| p.is_selected());
    let (path, rtt) = match selected {
        Some(p) => (format!("{:?}", p.remote_addr()), p.rtt()),
        None => ("aucun".to_string(), Duration::ZERO),
    };
    let via_proxy = path.contains(&proxy.to_string());
    let rate = total as f64 / seconds;
    println!(
        "config={} rtt_cible={} ms rtt_mesuré={:.0} ms flux={} volume={} Mo durée={:.1} s débit={:.1} Mo/s ({:.0} Mbit/s) chemin={}{}",
        if args.tuned { "lugus" } else { "defaut" },
        args.rtt_ms,
        rtt.as_secs_f64() * 1000.0,
        args.streams,
        total / 1_000_000,
        seconds,
        rate / 1e6,
        rate * 8.0 / 1e6,
        path,
        if via_proxy { "" } else { " (ATTENTION : pas par le relais simulé)" }
    );

    // Côté émetteur : pertes et fenêtre de congestion du chemin utilisé.
    if let Ok(Ok(sender_conn)) = serve.await {
        if let Some(p) = sender_conn.paths().iter().find(|p| p.is_selected()) {
            let st = p.stats();
            println!(
                "  émetteur : paquets={} perdus={} ({:.2} %) épisodes_congestion={} cwnd_final={:.2} Mo",
                st.sent_packets,
                st.lost_packets,
                st.lost_packets as f64 * 100.0 / st.sent_packets.max(1) as f64,
                st.congestion_events,
                st.cwnd as f64 / 1e6
            );
        }
        sender_conn.close(0u32.into(), b"fin");
    }
    conn.close(0u32.into(), b"fin");
    receiver.close().await;
    sender.close().await;
    Ok(())
}
