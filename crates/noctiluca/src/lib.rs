//! Noctiluca : la lumière qui montre où aller.
//!
//! Ce crate s'occupe de la connectivité :
//!
//! - un endpoint iroh avec une clé Ed25519 éphémère, propre à chaque transfert ;
//! - la publication des adresses de l'émetteur dans la DHT Mainline (pkarr),
//!   signées par cette clé, et leur résolution côté récepteur ;
//! - la connexion QUIC directe quand c'est possible : réseau local, IPv6, port
//!   ouvert automatiquement par iroh (UPnP, PCP, NAT-PMP) ou hole punching ;
//! - le repli sur les relais publics d'iroh, chiffrés de bout en bout.
//!
//! Le hole punching est coordonné par iroh à travers ses relais. La « boîte aux
//! lettres » dans la DHT, prévue à l'origine, n'est donc pas nécessaire pour
//! l'instant. Elle reste une option si l'on veut se passer des relais.
//!
//! Aucun serveur iroh.link n'est utilisé pour la découverte : seulement la DHT.

use std::fmt;
use std::net::IpAddr;
use std::time::Duration;

use anyhow::{anyhow, Result};
use iroh::address_lookup::{AddrFilter, AddressLookup, MemoryLookup};
use iroh::endpoint::{presets, QuicTransportConfig, VarInt};
pub use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, PublicKey, RelayMode, SecretKey, TransportAddr};
use iroh_mainline_address_lookup::DhtAddressLookup;
use lugus_core::error::{Coded, ErrorCode};
use lugus_core::link::LugusLink;
use lugus_core::protocol::Message;
use lugus_core::{wire, ALPN};
use n0_future::StreamExt;

/// Délai entre deux recherches de l'émetteur dans la DHT.
const RETRY_DELAY: Duration = Duration::from_secs(3);

/// Convertit une erreur iroh ou QUIC en `anyhow::Error`, en gardant son message.
///
/// Les erreurs d'iroh utilisent `n0-error`. Passer par leur affichage évite de
/// dépendre de la façon dont elles implémentent `std::error::Error`.
pub fn net_err(err: impl fmt::Display) -> anyhow::Error {
    anyhow!("{err:#}")
}

/// Rôle de l'endpoint : l'émetteur publie ses adresses, le récepteur ne fait que
/// chercher celles de l'émetteur.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Sender,
    Receiver,
}

/// Chemin réellement emprunté par une connexion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    /// Adresse privée : les deux machines sont sur le même réseau.
    Local,
    /// Adresse publique : connexion directe à travers Internet.
    Direct,
    /// Passage par un relais (chiffré de bout en bout).
    Relay,
    /// Aucun chemin sélectionné pour l'instant.
    Unknown,
}

impl PathKind {
    /// Identifiant stable, pour l'interface : `local`, `direct`, `relay`, `unknown`.
    pub fn code(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Direct => "direct",
            Self::Relay => "relay",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for PathKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Local => "réseau local",
            Self::Direct => "direct",
            Self::Relay => "relais",
            Self::Unknown => "inconnu",
        };
        f.write_str(label)
    }
}

/// Fenêtre de réception d'un flux (un fichier) : ce que l'émetteur peut avoir
/// en route sur ce flux avant d'attendre le destinataire. Le débit d'un fichier
/// plafonne à fenêtre ÷ aller-retour : avec la valeur par défaut d'iroh
/// (1,25 Mo), 35 Mo/s à 30 ms et 7,7 Mo/s à 150 ms (mesuré). 16 Mio couvrent
/// 1 Gbit/s jusqu'à environ 130 ms d'aller-retour.
pub const STREAM_WINDOW: u32 = 16 * 1024 * 1024;

/// Fenêtre de toute la connexion, et tampon d'envoi : 4 fichiers en parallèle
/// avec leur fenêtre pleine. Borne aussi la mémoire face à un pair qui
/// ouvrirait beaucoup de flux (par défaut, la fenêtre de connexion est
/// illimitée).
pub const CONNECTION_WINDOW: u32 = 64 * 1024 * 1024;

/// Délai au bout duquel une connexion muette est déclarée perdue, en
/// millisecondes. iroh envoie un battement toutes les 5 s : une machine
/// partie sans prévenir (plantage, coupure réseau) est détectée en 10 s, au
/// lieu de 30 s par défaut. Pendant ce délai, l'émetteur reste occupé avec
/// l'ancienne connexion et ne peut pas accepter la reprise.
pub const IDLE_TIMEOUT_MS: u32 = 10_000;

/// Réglages QUIC de Lugus. Mesurés avec `examples/bench_quic.rs` (aller-retour
/// simulé de 30, 80 et 150 ms) : voir `docs/ROADMAP.md`.
pub fn transport_config() -> QuicTransportConfig {
    QuicTransportConfig::builder()
        .max_idle_timeout(Some(VarInt::from_u32(IDLE_TIMEOUT_MS).into()))
        .stream_receive_window(VarInt::from_u32(STREAM_WINDOW))
        .receive_window(VarInt::from_u32(CONNECTION_WINDOW))
        .send_window(u64::from(CONNECTION_WINDOW))
        .build()
}

/// Endpoint Lugus : une clé éphémère, un socket QUIC, la découverte par la DHT.
pub struct Beacon {
    endpoint: Endpoint,
}

/// Réseau où chercher l'autre machine.
#[derive(Debug, Clone, Default)]
pub enum Network {
    /// Internet : DHT BitTorrent et relais. C'est le seul réseau de
    /// l'application et de la ligne de commande.
    #[default]
    Internet,
    /// Tests : 127.0.0.1 seulement, sans relais ni DHT. L'émetteur inscrit son
    /// adresse dans ce carnet partagé en mémoire, le destinataire l'y trouve.
    Local(MemoryLookup),
}

impl Network {
    /// Réseau de test, avec un carnet d'adresses neuf à partager entre
    /// l'émetteur et le destinataire.
    pub fn local() -> Self {
        Network::Local(MemoryLookup::new())
    }
}

impl Beacon {
    /// Crée un endpoint avec une clé neuve, sur internet. Doit être appelé dans
    /// un runtime Tokio.
    pub async fn bind(role: Role) -> Result<Self> {
        Self::bind_on(role, &Network::Internet).await
    }

    /// Comme `bind`, sur le réseau choisi.
    pub async fn bind_on(role: Role, network: &Network) -> Result<Self> {
        let book = match network {
            Network::Internet => return Self::bind_internet(role).await,
            Network::Local(book) => book,
        };
        let endpoint = Endpoint::builder(presets::Minimal)
            .secret_key(SecretKey::generate())
            .alpns(vec![ALPN.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .transport_config(transport_config())
            .address_lookup(book.clone())
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")
            .map_err(net_err)?
            .bind()
            .await
            .map_err(net_err)?;
        if role == Role::Sender {
            let addr = endpoint
                .bound_sockets()
                .into_iter()
                .fold(EndpointAddr::new(endpoint.id()), EndpointAddr::with_ip_addr);
            book.add_endpoint_info(addr);
        }
        Ok(Self { endpoint })
    }

    async fn bind_internet(role: Role) -> Result<Self> {
        let secret_key = SecretKey::generate();

        // Clé éphémère et lien privé : on peut publier les adresses IP, pas
        // seulement l'URL du relais, pour permettre les connexions directes.
        let dht = match role {
            Role::Sender => DhtAddressLookup::builder().addr_filter(AddrFilter::unfiltered()),
            Role::Receiver => DhtAddressLookup::builder().no_publish(),
        };

        // Preset `Minimal` : uniquement le fournisseur cryptographique, sans les
        // serveurs DNS d'iroh.link. La découverte passe seulement par la DHT.
        let endpoint = Endpoint::builder(presets::Minimal)
            .secret_key(secret_key)
            .alpns(vec![ALPN.to_vec()])
            .relay_mode(RelayMode::Default)
            .transport_config(transport_config())
            .address_lookup(dht)
            .bind()
            .await
            .map_err(net_err)?;

        Ok(Self { endpoint })
    }

    /// Attend que l'endpoint soit joignable (connexion au relais établie).
    ///
    /// La publication dans la DHT démarre ensuite en arrière-plan et peut
    /// prendre quelques secondes : iroh ne permet pas d'attendre sa fin.
    pub async fn online(&self) {
        self.endpoint.online().await;
    }

    /// Lien de réception, construit à partir de la clé publique éphémère.
    pub fn link(&self) -> LugusLink {
        LugusLink::new(*self.endpoint.id().as_bytes())
    }

    /// Adresses IP locales connues de l'endpoint (pour l'affichage).
    pub fn ip_addrs(&self) -> Vec<String> {
        self.endpoint
            .addr()
            .ip_addrs()
            .map(|addr| addr.to_string())
            .collect()
    }

    /// Attend la prochaine connexion entrante avec l'ALPN `lugus/1`.
    ///
    /// Renvoie `Ok(None)` quand l'endpoint est fermé. Les connexions qui échouent
    /// pendant la négociation sont ignorées.
    pub async fn accept(&self) -> Result<Option<Connection>> {
        while let Some(incoming) = self.endpoint.accept().await {
            let mut accepting = match incoming.accept() {
                Ok(accepting) => accepting,
                Err(_) => continue,
            };
            let alpn = match accepting.alpn().await {
                Ok(alpn) => alpn,
                Err(_) => continue,
            };
            if alpn != ALPN {
                continue;
            }
            match accepting.await {
                Ok(conn) => return Ok(Some(conn)),
                Err(_) => continue,
            }
        }
        Ok(None)
    }

    /// Se connecte à l'émetteur désigné par le lien.
    ///
    /// iroh cherche les adresses dans la DHT, tente tous les chemins et garde le
    /// meilleur. L'identité de l'émetteur est vérifiée par TLS : la clé du lien
    /// est sa clé publique.
    pub async fn connect(&self, link: &LugusLink) -> Result<Connection> {
        let remote = PublicKey::from_bytes(link.key()).map_err(net_err)?;
        self.endpoint.connect(remote, ALPN).await.map_err(net_err)
    }

    /// Comme `connect`, en réessayant jusqu'à `timeout`. iroh abandonne dès
    /// qu'une recherche dans la DHT ne trouve rien (« No addressing information
    /// available ») : c'est fréquent juste après la publication du lien, ou
    /// quand la DHT répond mal sur le moment. `on_retry` est appelé avant
    /// chaque nouvel essai, avec son numéro.
    pub async fn connect_patiently(
        &self,
        link: &LugusLink,
        timeout: Duration,
        mut on_retry: impl FnMut(u32),
    ) -> Result<Connection> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut attempt = 1u32;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let last = match tokio::time::timeout(left, self.connect(link)).await {
                Ok(Ok(conn)) => return Ok(conn),
                Ok(Err(err)) => err,
                Err(_) => {
                    return Err(Coded::new(
                        ErrorCode::NotFound,
                        "émetteur introuvable dans le délai imparti",
                    )
                    .into())
                }
            };
            if tokio::time::Instant::now() + RETRY_DELAY >= deadline {
                return Err(last.context(Coded::new(
                    ErrorCode::NotFound,
                    "émetteur introuvable : vérifie que Lugus est toujours ouvert chez \
                     l'expéditeur et que le lien est le bon",
                )));
            }
            tokio::time::sleep(RETRY_DELAY).await;
            attempt += 1;
            on_retry(attempt);
        }
    }

    /// Ferme proprement l'endpoint et ses connexions.
    pub async fn close(self) {
        self.endpoint.close().await;
    }
}

/// Session abandonnée sans `close` (bouton Arrêter, tâche annulée) : on ferme
/// quand même proprement, pour que l'autre machine le sache tout de suite et
/// n'attende pas le délai d'inactivité. Sans cela, l'émetteur resterait
/// occupé avec la connexion morte et refuserait la reprise pendant ce délai.
impl Drop for Beacon {
    fn drop(&mut self) {
        if self.endpoint.is_closed() {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let endpoint = self.endpoint.clone();
            runtime.spawn(async move { endpoint.close().await });
        }
    }
}

impl Beacon {
    /// Clé publique de cet endpoint.
    pub fn key(&self) -> [u8; 32] {
        *self.endpoint.id().as_bytes()
    }
}

/// Clé publique du pair, authentifiée par TLS.
pub fn remote_key(conn: &Connection) -> [u8; 32] {
    *conn.remote_id().as_bytes()
}

/// Secret de 32 octets propre à cette session TLS (RFC 5705), identique des
/// deux côtés de la connexion. Sert à lier l'authentification à la connexion.
pub fn channel_binding(conn: &Connection, label: &[u8]) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    conn.export_keying_material(&mut out, label, b"")
        .map_err(|e| anyhow!("export de clé TLS impossible : {e:?}"))?;
    Ok(out)
}

/// Envoie un message sous forme de trame (longueur + postcard).
pub async fn send_msg(stream: &mut SendStream, message: &Message) -> Result<()> {
    let frame = wire::encode(message)?;
    stream.write_all(&frame).await.map_err(lost)
}

/// Erreur d'un flux déjà ouvert : la connexion est perdue.
pub fn lost(err: impl fmt::Display) -> anyhow::Error {
    Coded::new(ErrorCode::ConnectionLost, format!("{err:#}")).into()
}

/// Taille maximale d'un message pendant la poignée de main, avant authentification.
pub const HANDSHAKE_MAX_LEN: usize = 4096;

/// Lit le prochain message tramé, en refusant les corps de plus de `max_len` octets.
pub async fn recv_msg(stream: &mut RecvStream, max_len: usize) -> Result<Message> {
    let mut header = [0u8; wire::HEADER_LEN];
    stream.read_exact(&mut header).await.map_err(lost)?;
    let len = wire::body_len(header)?;
    if len > max_len {
        return Err(anyhow!(
            "message trop long : {len} octets (maximum {max_len})"
        ));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await.map_err(lost)?;
    Ok(wire::decode(&body)?)
}

/// Attend que le lien de `key` soit réellement trouvable dans la DHT, en le
/// cherchant avec un client distinct, comme le fera le destinataire.
/// Renvoie `false` si rien n'est trouvé avant `timeout`.
pub async fn wait_until_published(key: [u8; 32], timeout: Duration) -> Result<bool> {
    let id = PublicKey::from_bytes(&key).map_err(net_err)?;
    let lookup = DhtAddressLookup::builder()
        .no_publish()
        .build()
        .map_err(net_err)?;
    let search = async {
        loop {
            if let Some(mut found) = lookup.resolve(id) {
                while let Some(item) = found.next().await {
                    if item.is_ok() {
                        return true;
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    };
    Ok(tokio::time::timeout(timeout, search).await.unwrap_or(false))
}

/// Chemin actuellement sélectionné par la connexion.
pub fn current_path(conn: &Connection) -> PathKind {
    conn.paths()
        .iter()
        .find(|path| path.is_selected())
        .map(|path| classify(path.remote_addr()))
        .unwrap_or(PathKind::Unknown)
}

fn classify(addr: &TransportAddr) -> PathKind {
    match addr {
        TransportAddr::Relay(_) => PathKind::Relay,
        TransportAddr::Ip(socket) if is_private(socket.ip()) => PathKind::Local,
        TransportAddr::Ip(_) => PathKind::Direct,
        _ => PathKind::Unknown,
    }
}

fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            v6.is_loopback()
                // fc00::/7 : adresses locales uniques
                || (first & 0xfe00) == 0xfc00
                // fe80::/10 : adresses de lien local
                || (first & 0xffc0) == 0xfe80
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_addresses_are_local() {
        assert!(is_private("192.168.1.20".parse().unwrap()));
        assert!(is_private("10.0.0.5".parse().unwrap()));
        assert!(is_private("fe80::1".parse().unwrap()));
        assert!(is_private("fd12:3456::1".parse().unwrap()));
        assert!(!is_private("8.8.8.8".parse().unwrap()));
        assert!(!is_private("2a01:e0a::1".parse().unwrap()));
    }
}
