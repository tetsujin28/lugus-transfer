//! Cœur de Lugus Transfer.
//!
//! Ce crate ne fait ni réseau ni accès disque. Il contient le vocabulaire commun
//! de l'application : le format du lien, le code d'accès, la règle des essais,
//! les messages du protocole et les états d'une session.

pub mod code;
pub mod error;
pub mod limiter;
pub mod link;
pub mod protocol;
pub mod session;
pub mod wire;

/// Version du protocole, annoncée dans le message `Hello` et dans le lien.
/// Version 2 (Lugus 0.4) : l'accusé de réception liste les fichiers en échec.
pub const PROTOCOL_VERSION: u8 = 2;

/// Identifiant de protocole (ALPN) utilisé par la connexion QUIC.
pub const ALPN: &[u8] = b"lugus/1";

/// Schéma des liens : `lugus://r/<clé>`.
pub const LINK_SCHEME: &str = "lugus";

/// Nombre d'essais de code autorisés par lien, tous destinataires confondus.
pub const MAX_CODE_ATTEMPTS: u32 = 3;

/// Durée de validité par défaut d'un lien, en secondes (24 h).
pub const DEFAULT_LINK_TTL_SECS: u64 = 24 * 60 * 60;
