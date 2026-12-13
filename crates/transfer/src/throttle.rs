//! Limite de débit de cette machine, réglable à tout moment (Réglages,
//! option `--limit` de la ligne de commande), même pendant un transfert.
//!
//! Un seau de jetons partagé par tous les fichiers en cours : la limite porte
//! sur le total. L'émetteur ralentit ses envois ; le destinataire ralentit ses
//! lectures, et le contrôle de flux de QUIC fait ralentir l'émetteur. Le débit
//! réel est donc le plus bas des deux réglages.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use lugus_core::protocol::BLOCK_SIZE;

/// Limite de cette machine, partagée par l'émetteur et le destinataire.
pub static THROTTLE: LazyLock<Throttle> = LazyLock::new(Throttle::new);

/// Octets par seconde pour une limite exprimée en mégabits par seconde.
pub fn mbits_to_bytes(mbits: u64) -> u64 {
    mbits.saturating_mul(125_000)
}

pub struct Throttle {
    /// Octets par seconde ; 0 : pas de limite.
    rate: AtomicU64,
    bucket: Mutex<Bucket>,
}

struct Bucket {
    /// Jetons disponibles, en octets ; négatif : dette à rembourser en attendant.
    tokens: f64,
    last: Instant,
}

impl Default for Throttle {
    fn default() -> Self {
        Self::new()
    }
}

impl Throttle {
    pub fn new() -> Self {
        Self {
            rate: AtomicU64::new(0),
            bucket: Mutex::new(Bucket {
                tokens: 0.0,
                last: Instant::now(),
            }),
        }
    }

    /// Fixe la limite en octets par seconde (0 : aucune). Prend effet au
    /// bloc suivant.
    pub fn set_rate(&self, bytes_per_sec: u64) {
        self.rate.store(bytes_per_sec, Ordering::Relaxed);
    }

    /// Limite actuelle en octets par seconde (0 : aucune).
    pub fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    /// Compte `bytes` qui viennent de passer et rend le temps à attendre pour
    /// rester sous la limite. Le seau se remplit au débit limite, jusqu'à une
    /// demi-seconde de débit (au moins un bloc) : de courts à-coups sont
    /// permis, la moyenne reste sous la limite.
    pub fn charge(&self, bytes: u64, now: Instant) -> Duration {
        let rate = self.rate();
        let mut bucket = self.bucket.lock().expect("verrou empoisonné");
        let elapsed = now.saturating_duration_since(bucket.last).as_secs_f64();
        bucket.last = now;
        if rate == 0 {
            bucket.tokens = 0.0;
            return Duration::ZERO;
        }
        let rate = rate as f64;
        let burst = (rate * 0.5).max(BLOCK_SIZE as f64);
        bucket.tokens = (bucket.tokens + elapsed * rate).min(burst);
        bucket.tokens -= bytes as f64;
        if bucket.tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-bucket.tokens / rate)
        }
    }

    /// Compte `bytes` et attend ce qu'il faut pour rester sous la limite.
    pub async fn pace(&self, bytes: u64) {
        let wait = self.charge(bytes, Instant::now());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1_000_000;

    #[test]
    fn no_limit_never_waits() {
        let throttle = Throttle::new();
        let now = Instant::now();
        assert_eq!(throttle.charge(100 * MB, now), Duration::ZERO);
    }

    #[test]
    fn average_stays_under_the_limit() {
        // 100 Mbit/s = 12,5 Mo/s ; 25 Mo d'un coup : on attend environ 2 s,
        // moins l'avance accumulée (au plus le seau plein).
        let throttle = Throttle::new();
        throttle.set_rate(mbits_to_bytes(100));
        let start = Instant::now();
        throttle.charge(0, start);
        let wait = throttle.charge(25 * MB, start);
        assert!((wait.as_secs_f64() - 2.0).abs() < 0.01, "{wait:?}");

        // En respectant les attentes, le débit moyen est la limite.
        let throttle = Throttle::new();
        throttle.set_rate(mbits_to_bytes(100));
        let start = Instant::now();
        throttle.charge(0, start);
        let mut now = start;
        let mut sent = 0u64;
        for _ in 0..50 {
            sent += BLOCK_SIZE;
            now += throttle.charge(BLOCK_SIZE, now);
        }
        let rate = sent as f64 / now.duration_since(start).as_secs_f64();
        assert!((rate - 12_500_000.0).abs() < 12_500.0, "{rate} octets/s");
    }

    #[test]
    fn idle_time_gives_only_a_short_burst() {
        let throttle = Throttle::new();
        throttle.set_rate(mbits_to_bytes(80)); // 10 Mo/s
        let start = Instant::now();
        throttle.charge(0, start);
        // Une minute sans rien : le seau ne garde qu'une demi-seconde (5 Mo).
        let later = start + Duration::from_secs(60);
        assert_eq!(throttle.charge(5 * MB, later), Duration::ZERO);
        let wait = throttle.charge(10 * MB, later);
        assert!((wait.as_secs_f64() - 1.0).abs() < 0.01, "{wait:?}");
    }

    #[test]
    fn limit_can_change_during_a_transfer() {
        let throttle = Throttle::new();
        throttle.set_rate(mbits_to_bytes(8)); // 1 Mo/s
        let start = Instant::now();
        throttle.charge(0, start);
        assert!(throttle.charge(5 * MB, start) > Duration::from_secs(4));
        // Limite levée : plus d'attente, la dette est oubliée.
        throttle.set_rate(0);
        assert_eq!(throttle.charge(MB, start), Duration::ZERO);
        throttle.set_rate(mbits_to_bytes(8));
        assert_eq!(throttle.charge(0, start), Duration::ZERO);
    }

    #[test]
    fn megabits_are_converted() {
        assert_eq!(mbits_to_bytes(100), 12_500_000);
        assert_eq!(mbits_to_bytes(0), 0);
    }
}
