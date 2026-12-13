//! Sessions complètes d'envoi et de réception, utilisées par le `cli` et par
//! l'application. Le déroulement est signalé par des `Event`, sérialisables pour
//! l'interface.
//!
//! - `run_sender` : publie le lien, attend le destinataire, vérifie le code
//!   (3 essais), sert les fichiers, reçoit l'accusé. Reste en attente après une
//!   coupure pour permettre la reprise. Le lien expire au bout de 24 h.
//! - `run_receiver` : (attend l'heure de départ en mode Noctiluca), trouve
//!   l'émetteur, s'authentifie, laisse l'utilisateur choisir les fichiers (sauf
//!   en mode Noctiluca, où tout est reçu), reçoit et vérifie les fichiers, écrit
//!   le MHL, envoie l'accusé.
//!
//! Les deux gardent la machine éveillée pendant toute la session et peuvent la
//! mettre en veille ou l'éteindre à la fin.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use lugus_auth::{Handshake, Side, EXPORTER_LABEL};
use lugus_core::code::AccessCode;
use lugus_core::error::{Coded, ErrorCode};
use lugus_core::limiter::{AttemptLimiter, Verdict};
use lugus_core::link::{LinkError, LugusLink};
use lugus_core::protocol::{
    FailReason, FailedFile, FileKind, Manifest, Message, ProtocolError, Selection,
};
use lugus_core::{wire, DEFAULT_LINK_TTL_SECS, PROTOCOL_VERSION};
use lugus_noctiluca::{
    channel_binding, current_path, net_err, recv_msg, remote_key, send_msg, Beacon, Connection,
    Network, RecvStream, Role, SendStream, HANDSHAKE_MAX_LEN,
};
use lugus_store::mhl::{write_mhl, MhlEntry};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::power::{self, Awake, EndAction};
use crate::{Failed, PeerProgress, Received, Source, SourceSpec, DEFAULT_PARALLEL_FILES};

/// Délai maximal pour trouver l'émetteur dans la DHT et s'y connecter.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(90);
/// Délai maximal pour joindre un relais au démarrage.
const ONLINE_TIMEOUT: Duration = Duration::from_secs(20);
/// Délai maximal pour une poignée de main complète, côté émetteur.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// Délai laissé au pair pour lire nos derniers messages avant de fermer.
const LINGER: Duration = Duration::from_secs(5);
/// Intervalle des événements de progression.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);
/// Intervalle des messages `Status` du récepteur vers l'émetteur.
const STATUS_INTERVAL: Duration = Duration::from_secs(1);
/// Délai maximal pour confirmer la publication du lien dans la DHT.
const PUBLISH_CHECK_TIMEOUT: Duration = Duration::from_secs(90);
/// Marge gardée libre sur le disque de destination en plus des fichiers
/// (journaux, MHL, métadonnées du système de fichiers).
pub const SPACE_MARGIN: u64 = 64 * 1024 * 1024;

/// Nom de l'outil inscrit dans les MHL.
pub const TOOL_NAME: &str = concat!(
    "Lugus Transfer ",
    env!("CARGO_PKG_VERSION"),
    " (Domingo Olmo Martin)"
);

/// Déroulement d'une session. `path` vaut `local`, `direct`, `relay` ou `unknown`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    // --- Émetteur
    /// Analyse des fichiers à envoyer.
    Preparing,
    /// Lien créé et en cours de publication, en attente du destinataire.
    Ready {
        link: String,
        code: String,
        name: String,
        files: usize,
        bytes: u64,
        /// `false` si aucun relais n'a pu être joint : connexions directes seulement.
        relay: bool,
    },
    /// Le lien a été retrouvé dans la DHT : le destinataire peut le joindre.
    Published {
        seconds: f32,
    },
    /// Le lien n'a pas encore été retrouvé dans la DHT après 90 s.
    PublishSlow,
    NewCode {
        code: String,
    },
    /// Connexion entrante, avant vérification du code.
    Incoming {
        path: String,
    },
    /// Un destinataire s'est trompé de code.
    WrongCode {
        remaining: u32,
    },
    /// 3 essais ratés : il faut un nouveau code (`SenderCommand::NewCode`).
    Locked,
    Authenticated {
        path: String,
    },
    Selected {
        files: usize,
        bytes: u64,
    },
    /// Transfert coupé : le lien reste valable, en attente d'une reprise.
    Interrupted {
        message: String,
        code: Option<ErrorCode>,
        params: BTreeMap<String, String>,
    },
    /// Accusé de réception authentique reçu. `files` et `bytes` : ce qui a
    /// été reçu et vérifié ; `failed` : les fichiers choisis qui n'ont pas pu
    /// être livrés (vide si tout est passé).
    Delivered {
        files: u32,
        bytes: u64,
        receipt: String,
        path: String,
        failed: Vec<FailedEntry>,
    },
    /// Lien expiré sans livraison.
    Expired,

    // --- Récepteur
    /// Mode Noctiluca : attente de l'heure de départ.
    Waiting {
        until: String,
        seconds: u64,
    },
    Searching,
    /// L'émetteur n'a pas encore été trouvé, nouvel essai (numéro `attempt`).
    SearchRetry {
        attempt: u32,
    },
    Found {
        seconds: f32,
        path: String,
    },
    Manifest {
        name: String,
        files: usize,
        bytes: u64,
        originals: usize,
        proxies: usize,
        sidecars: usize,
    },
    /// Le contenu proposé, en attente du choix de l'utilisateur
    /// (`ReceiveOptions` avec un canal de choix). L'indice de chaque fichier
    /// est sa position dans `files`. `free` : espace libre à destination (absent
    /// s'il n'a pas pu être lu) ; `margin` : marge à garder en plus.
    Choose {
        files: Vec<ChoiceEntry>,
        free: Option<u64>,
        margin: u64,
    },
    /// Fichiers choisis par l'utilisateur.
    Chosen {
        files: usize,
        bytes: u64,
    },
    FileVerified {
        path: String,
        size: u64,
        uncached: bool,
    },
    /// Un fichier n'a pas pu être livré ; les autres continuent. `detail` est
    /// le message d'origine du moteur, pour le journal.
    FileFailed {
        path: String,
        size: u64,
        reason: FailReason,
        detail: String,
    },
    /// Réception terminée. `files` et `bytes` : ce qui a été reçu et vérifié ;
    /// `failed` : les fichiers en échec (vide si tout est passé). `mhl` est
    /// vide si aucun fichier n'a été vérifié (pas de MHL écrit).
    Received {
        files: usize,
        bytes: u64,
        seconds: f64,
        mhl: String,
        folder: String,
        path: String,
        failed: Vec<FailedEntry>,
    },

    /// Toutes les données sont reçues et vérifiées ; étape finale en cours :
    /// `mhl` (écriture du MHL) ou `receipt` (envoi de l'accusé).
    Finalizing {
        step: String,
    },

    // --- Commun
    /// `done` : octets envoyés ou reçus ; `verified` : octets relus et vérifiés
    /// sur le disque du destinataire.
    Progress {
        done: u64,
        verified: u64,
        total: u64,
        path: String,
    },
    /// Action de fin sur le point d'être exécutée.
    EndAction {
        action: EndAction,
    },
    /// Erreur. `message` : texte français complet, pour le journal et la
    /// ligne de commande ; `code` et `params` : pour la traduction par
    /// l'interface (absents pour les erreurs sans code).
    Error {
        message: String,
        code: Option<ErrorCode>,
        params: BTreeMap<String, String>,
    },
}

/// Un fichier qui n'a pas pu être livré, pour le bilan de fin.
#[derive(Debug, Clone, Serialize)]
pub struct FailedEntry {
    pub path: String,
    pub size: u64,
    pub reason: FailReason,
}

impl FailedEntry {
    /// Entrée du bilan pour le fichier `file` du manifeste (`None` si l'indice
    /// est hors du manifeste).
    fn of(manifest: &Manifest, file: u32, reason: FailReason) -> Option<Self> {
        manifest.files.get(file as usize).map(|f| FailedEntry {
            path: f.path.clone(),
            size: f.size,
            reason,
        })
    }
}

/// Un fichier proposé par l'émetteur, pour l'écran de choix.
#[derive(Debug, Clone, Serialize)]
pub struct ChoiceEntry {
    pub path: String,
    pub size: u64,
    pub kind: FileKind,
    /// Octets déjà présents à destination (reprise ou fichier déjà reçu) :
    /// ils ne prendront pas de place en plus.
    pub present: u64,
}

/// Canal par lequel l'interface donne les fichiers choisis (indices dans le
/// manifeste) à une réception en cours.
pub type Choices = mpsc::UnboundedReceiver<Vec<u32>>;

/// Reçoit les événements d'une session.
pub type Emit = Arc<dyn Fn(Event) + Send + Sync>;

/// Commandes envoyées à une session d'envoi en cours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SenderCommand {
    /// Nouveau code d'accès (le lien ne change pas).
    NewCode,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SendOptions {
    /// Une ou plusieurs sources (dossiers, fichiers, disques différents).
    pub sources: Vec<SourceSpec>,
    #[serde(default)]
    pub end_action: EndAction,
    /// Réseau : internet pour l'application et la ligne de commande ;
    /// `Network::local()` pour les tests.
    #[serde(skip)]
    pub network: Network,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReceiveOptions {
    pub link: String,
    pub code: String,
    pub dest: PathBuf,
    #[serde(default = "default_parallel")]
    pub parallel: usize,
    /// Mode Noctiluca : heure de départ `HH:MM`.
    #[serde(default)]
    pub start_at: Option<String>,
    #[serde(default)]
    pub end_action: EndAction,
    /// Réseau : le même que l'émetteur (internet, sauf dans les tests).
    #[serde(skip)]
    pub network: Network,
}

fn default_parallel() -> usize {
    DEFAULT_PARALLEL_FILES
}

// ---------------------------------------------------------------------------
// Émetteur
// ---------------------------------------------------------------------------

pub async fn run_sender(
    options: SendOptions,
    emit: Emit,
    mut commands: mpsc::UnboundedReceiver<SenderCommand>,
) -> Result<()> {
    emit(Event::Preparing);
    let specs = options.sources.clone();
    let first = specs
        .first()
        .map(|s| s.path.display().to_string())
        .unwrap_or_default();
    let source = tokio::task::spawn_blocking(move || Source::from_specs(&specs))
        .await?
        .with_context(|| format!("lecture de {first} impossible"))?;
    if source.manifest().files.is_empty() {
        return Err(Coded::new(
            ErrorCode::NothingToSend,
            format!("aucun fichier à envoyer dans {first}"),
        )
        .into());
    }
    let source = Arc::new(source);
    let _awake = Awake::hold("Lugus Transfer : envoi en cours");

    let mut access = AccessCode::generate().context("génération du code")?;
    let mut limiter = AttemptLimiter::default();

    let beacon = Beacon::bind_on(Role::Sender, &options.network).await?;
    let internet = matches!(options.network, Network::Internet);
    let relay = internet
        && tokio::time::timeout(ONLINE_TIMEOUT, beacon.online())
            .await
            .is_ok();
    let manifest = source.manifest();
    emit(Event::Ready {
        link: beacon.link().to_string(),
        code: access.to_string(),
        name: manifest.name.clone(),
        files: manifest.files.len(),
        bytes: manifest.total_bytes(),
        relay,
    });
    // Annulée automatiquement à la fin de la session. Sans objet hors
    // d'internet (tests en local).
    let _publish_check = internet.then(|| {
        AbortOnDrop::new({
            let emit = emit.clone();
            let key = beacon.key();
            tokio::spawn(async move {
                let started = Instant::now();
                match lugus_noctiluca::wait_until_published(key, PUBLISH_CHECK_TIMEOUT).await {
                    Ok(true) => emit(Event::Published {
                        seconds: started.elapsed().as_secs_f32(),
                    }),
                    _ => emit(Event::PublishSlow),
                }
            })
        })
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(DEFAULT_LINK_TTL_SECS);
    let mut commands_open = true;
    // Connexion arrivée pendant une livraison (le destinataire qui revient
    // après une coupure), tenue en attente sans rien lui envoyer : elle est
    // traitée dès que la livraison en cours se termine. Une seule place.
    let mut pending: Option<Connection> = None;

    loop {
        let conn = if let Some(conn) = pending.take() {
            conn
        } else {
            tokio::select! {
                accepted = beacon.accept() => match accepted? {
                    Some(conn) => conn,
                    None => bail!("l'endpoint s'est fermé"),
                },
                command = commands.recv(), if commands_open => {
                    match command {
                        Some(SenderCommand::NewCode) => {
                            access = AccessCode::generate().context("génération du code")?;
                            limiter.reset_for_new_code();
                            emit(Event::NewCode { code: access.to_string() });
                        }
                        None => commands_open = false,
                    }
                    continue;
                }
                _ = tokio::time::sleep_until(deadline) => {
                    emit(Event::Expired);
                    beacon.close().await;
                    return Ok(());
                }
            }
        };
        emit(Event::Incoming {
            path: current_path(&conn).code().to_string(),
        });

        let handshake = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            sender_handshake(&conn, &access, &mut limiter, beacon.key()),
        )
        .await;

        match handshake {
            Ok(Ok(Some(accepted))) => {
                emit(Event::Authenticated {
                    path: current_path(&conn).code().to_string(),
                });
                // Pendant la livraison, une nouvelle connexion est acceptée et
                // mise en attente : sinon elle resterait dans la file d'iroh
                // et pourrait expirer avant que l'ancienne connexion, morte
                // sans prévenir, soit déclarée perdue.
                let delivery = deliver(&conn, source.clone(), accepted, &emit);
                tokio::pin!(delivery);
                let result = loop {
                    tokio::select! {
                        result = &mut delivery => break result,
                        incoming = beacon.accept(), if pending.is_none() => {
                            if let Ok(Some(next)) = incoming {
                                pending = Some(next);
                            }
                        }
                    }
                };
                match result {
                    Ok(()) => {
                        let _ = tokio::time::timeout(LINGER, conn.closed()).await;
                        break;
                    }
                    Err(err) => {
                        if let Event::Error {
                            message,
                            code,
                            params,
                        } = error_event(&err)
                        {
                            emit(Event::Interrupted {
                                message,
                                code,
                                params,
                            });
                        }
                        continue;
                    }
                }
            }
            Ok(Ok(None)) => {
                let _ = tokio::time::timeout(LINGER, conn.closed()).await;
            }
            Ok(Err(_)) => {}
            Err(_) => conn.close(1u32.into(), b"delai depasse"),
        }

        if limiter.is_locked() {
            emit(Event::Locked);
            let command = tokio::select! {
                command = commands.recv(), if commands_open => command,
                _ = tokio::time::sleep_until(deadline) => None,
                else => None,
            };
            match command {
                Some(SenderCommand::NewCode) => {
                    access = AccessCode::generate().context("génération du code")?;
                    limiter.reset_for_new_code();
                    emit(Event::NewCode {
                        code: access.to_string(),
                    });
                }
                None => {
                    emit(Event::Expired);
                    beacon.close().await;
                    return Ok(());
                }
            }
        } else if limiter.failures() > 0 {
            emit(Event::WrongCode {
                remaining: limiter.remaining(),
            });
        }
    }

    beacon.close().await;
    finish_with(options.end_action, &emit);
    Ok(())
}

/// Résultat d'une poignée de main réussie : flux de contrôle et clé de session.
struct Accepted {
    send: SendStream,
    recv: RecvStream,
    session_key: [u8; 32],
}

/// Poignée de main côté émetteur. `None` si la demande a été refusée (le pair
/// a reçu un message d'erreur).
async fn sender_handshake(
    conn: &Connection,
    access: &AccessCode,
    limiter: &mut AttemptLimiter,
    own_key: [u8; 32],
) -> Result<Option<Accepted>> {
    let (mut send, mut recv) = conn.accept_bi().await.map_err(net_err)?;

    match recv_msg(&mut recv, HANDSHAKE_MAX_LEN).await? {
        Message::Hello { version } if version == PROTOCOL_VERSION => {}
        Message::Hello { .. } => {
            let error = ProtocolError::UnsupportedVersion {
                supported: PROTOCOL_VERSION,
            };
            reject(&mut send, error).await?;
            return Ok(None);
        }
        _ => {
            reject(&mut send, ProtocolError::BadMessage).await?;
            return Ok(None);
        }
    }

    let Message::Pake { payload: peer_pake } = recv_msg(&mut recv, HANDSHAKE_MAX_LEN).await? else {
        reject(&mut send, ProtocolError::BadMessage).await?;
        return Ok(None);
    };

    // L'essai est réservé ici : il compte même si le pair abandonne ensuite.
    match limiter.begin(Instant::now()) {
        Verdict::Allowed => {}
        Verdict::WaitFor(wait) => {
            let error = ProtocolError::TooSoon {
                wait_secs: wait.as_secs().max(1),
            };
            reject(&mut send, error).await?;
            return Ok(None);
        }
        Verdict::Locked => {
            reject(&mut send, ProtocolError::CodeLocked).await?;
            return Ok(None);
        }
    }

    let context = lugus_auth::Context {
        sender_id: own_key,
        receiver_id: remote_key(conn),
        channel_binding: channel_binding(conn, EXPORTER_LABEL)?,
    };
    let (handshake, own_pake) = Handshake::start(Side::Sender, &access.password(), context);
    let session = match handshake.finish(&peer_pake) {
        Ok(session) => session,
        Err(_) => {
            reject(&mut send, ProtocolError::BadMessage).await?;
            return Ok(None);
        }
    };
    send_msg(&mut send, &Message::Pake { payload: own_pake }).await?;

    let Message::Confirm { tag } = recv_msg(&mut recv, HANDSHAKE_MAX_LEN).await? else {
        reject(&mut send, ProtocolError::BadMessage).await?;
        return Ok(None);
    };
    if !session.verify_peer(&tag) {
        let error = ProtocolError::WrongCode {
            remaining: limiter.remaining(),
        };
        reject(&mut send, error).await?;
        return Ok(None);
    }

    limiter.succeed();
    send_msg(
        &mut send,
        &Message::Confirm {
            tag: session.own_tag(),
        },
    )
    .await?;
    Ok(Some(Accepted {
        send,
        recv,
        session_key: *session.key(),
    }))
}

/// Après authentification : manifeste, sélection, service des fichiers, accusé.
async fn deliver(
    conn: &Connection,
    source: Arc<Source>,
    accepted: Accepted,
    emit: &Emit,
) -> Result<()> {
    let Accepted {
        mut send,
        mut recv,
        session_key,
    } = accepted;
    let manifest = source.manifest();

    send_msg(&mut send, &Message::Manifest(manifest.clone())).await?;
    let selection = match recv_msg(&mut recv, wire::MAX_FRAME_LEN).await? {
        Message::Select(selection) => selection,
        other => bail!("sélection attendue, reçu : {other:?}"),
    };
    if selection
        .files
        .iter()
        .any(|&i| (i as usize) >= manifest.files.len())
    {
        bail!("sélection invalide reçue");
    }
    let total: u64 = selection
        .files
        .iter()
        .map(|&i| manifest.files[i as usize].size)
        .sum();
    emit(Event::Selected {
        files: selection.files.len(),
        bytes: total,
    });

    let sent = Arc::new(AtomicU64::new(0));
    let peer = Arc::new(PeerProgress::default());
    // L'avancement affiché est celui du destinataire (reçu, vérifié), comme
    // un torrent : après une reprise, les deux côtés montrent le même chiffre.
    // Avant son premier `Status`, on montre ce qui a été envoyé.
    let read: Counters = {
        let sent = sent.clone();
        let peer = peer.clone();
        Arc::new(move || {
            (
                peer.received
                    .load(Ordering::Relaxed)
                    .max(sent.load(Ordering::Relaxed)),
                peer.verified.load(Ordering::Relaxed),
            )
        })
    };
    let ticker = AbortOnDrop::new(spawn_progress(
        emit.clone(),
        read.clone(),
        total,
        conn.clone(),
    ));
    let result = crate::serve(
        conn.clone(),
        source.clone(),
        recv,
        session_key,
        sent.clone(),
        peer.clone(),
    )
    .await;
    drop(ticker);
    let receipt = result?;
    if receipt
        .failed
        .iter()
        .any(|f| !selection.files.contains(&f.file))
    {
        bail!("accusé de réception incohérent : échec sur un fichier non choisi");
    }
    // L'accusé prouve ce qui a été vérifié chez le destinataire : tout, sauf
    // les fichiers en échec.
    emit(Event::Progress {
        done: total,
        verified: receipt.total_bytes.min(total),
        total,
        path: current_path(conn).code().to_string(),
    });

    let failed = receipt
        .failed
        .iter()
        .filter_map(|f| FailedEntry::of(manifest, f.file, f.reason))
        .collect();
    emit(Event::Delivered {
        files: receipt.file_count,
        bytes: receipt.total_bytes,
        receipt: lugus_store::hex(&receipt.final_hash),
        path: current_path(conn).code().to_string(),
        failed,
    });
    send.finish().map_err(net_err)?;
    Ok(())
}

async fn reject(send: &mut SendStream, error: ProtocolError) -> Result<()> {
    send_msg(send, &Message::Error(error)).await?;
    send.finish().map_err(net_err)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Récepteur
// ---------------------------------------------------------------------------

/// `choices` : si présent, la réception attend le choix des fichiers avant de
/// les demander. Ignoré en mode Noctiluca (personne n'est là pour choisir).
pub async fn run_receiver(
    options: ReceiveOptions,
    emit: Emit,
    choices: Option<Choices>,
) -> Result<()> {
    // Tout est vérifié en local avant d'attendre ou de contacter l'émetteur.
    let link: LugusLink = options.link.trim().parse().map_err(|err| match err {
        LinkError::UnsupportedVersion(_) => {
            Coded::new(ErrorCode::Version, format!("lien invalide : {err}"))
        }
        _ => Coded::new(ErrorCode::LinkInvalid, format!("lien invalide : {err}")),
    })?;
    let access: AccessCode = options.code.parse().context(Coded::new(
        ErrorCode::CodeInvalid,
        "code invalide (vérifié en local, aucun essai consommé)",
    ))?;
    let start_delay = match &options.start_at {
        Some(hhmm) if !hhmm.trim().is_empty() => Some((
            hhmm.trim().to_string(),
            power::delay_until(hhmm).map_err(anyhow::Error::msg)?,
        )),
        _ => None,
    };
    let mut choices = if start_delay.is_some() { None } else { choices };
    std::fs::create_dir_all(&options.dest)
        .with_context(|| format!("création de {} impossible", options.dest.display()))?;

    let _awake = Awake::hold("Lugus Transfer : réception en cours");

    if let Some((until, delay)) = start_delay {
        emit(Event::Waiting {
            until,
            seconds: delay.as_secs(),
        });
        tokio::time::sleep(delay).await;
    }

    emit(Event::Searching);
    let beacon = Beacon::bind_on(Role::Receiver, &options.network).await?;
    let started = Instant::now();
    let conn = {
        let emit = emit.clone();
        beacon
            .connect_patiently(&link, CONNECT_TIMEOUT, move |attempt| {
                emit(Event::SearchRetry { attempt })
            })
            .await?
    };
    if remote_key(&conn) != *link.key() {
        return Err(Coded::new(
            ErrorCode::WrongMachine,
            "la machine jointe n'est pas celle du lien",
        )
        .into());
    }
    emit(Event::Found {
        seconds: started.elapsed().as_secs_f32(),
        path: current_path(&conn).code().to_string(),
    });

    let (mut send, mut recv) = conn.open_bi().await.map_err(net_err)?;
    send_msg(
        &mut send,
        &Message::Hello {
            version: PROTOCOL_VERSION,
        },
    )
    .await?;

    let context = lugus_auth::Context {
        sender_id: *link.key(),
        receiver_id: beacon.key(),
        channel_binding: channel_binding(&conn, EXPORTER_LABEL)?,
    };
    let (handshake, own_pake) = Handshake::start(Side::Receiver, &access.password(), context);
    send_msg(&mut send, &Message::Pake { payload: own_pake }).await?;

    let session = match recv_msg(&mut recv, HANDSHAKE_MAX_LEN).await? {
        Message::Pake { payload } => handshake.finish(&payload)?,
        Message::Error(error) => return Err(refusal(&error).into()),
        other => bail!("réponse inattendue : {other:?}"),
    };
    send_msg(
        &mut send,
        &Message::Confirm {
            tag: session.own_tag(),
        },
    )
    .await?;

    match recv_msg(&mut recv, HANDSHAKE_MAX_LEN).await? {
        Message::Confirm { tag } if session.verify_peer(&tag) => {}
        Message::Confirm { .. } => {
            return Err(Coded::new(
                ErrorCode::SenderProof,
                "l'émetteur n'a pas prouvé qu'il connaît le code",
            )
            .into())
        }
        Message::Error(error) => return Err(refusal(&error).into()),
        other => bail!("réponse inattendue : {other:?}"),
    }

    let manifest = match recv_msg(&mut recv, wire::MAX_FRAME_LEN).await? {
        Message::Manifest(manifest) => manifest,
        other => bail!("manifeste attendu, reçu : {other:?}"),
    };
    if let Some(bad) = manifest
        .files
        .iter()
        .find(|f| !lugus_store::is_safe_relative_path(&f.path))
    {
        bail!("chemin dangereux dans le manifeste : {}", bad.path);
    }
    let layout = lugus_store::layout(&options.dest, &manifest)?;
    emit(manifest_event(&manifest));

    // Choix de l'utilisateur, ou tout le contenu. Proxys d'abord.
    let chosen = match choices.as_mut() {
        Some(choices) => {
            // Ce qui est déjà à destination, pour que l'écran de choix calcule
            // la place réellement nécessaire.
            let present = {
                let manifest = manifest.clone();
                let base = layout.base.clone();
                tokio::task::spawn_blocking(move || {
                    let all: Vec<u32> = (0..manifest.files.len() as u32).collect();
                    crate::already_received(&manifest, &all, &base)
                })
                .await?
            };
            let free = free_space(&options.dest).await;
            emit(Event::Choose {
                files: manifest
                    .files
                    .iter()
                    .zip(present)
                    .map(|(f, (_, present))| ChoiceEntry {
                        path: f.path.clone(),
                        size: f.size,
                        kind: f.kind,
                        present,
                    })
                    .collect(),
                free,
                margin: SPACE_MARGIN,
            });
            let picked = choices.recv().await.context("réception annulée")?;
            let chosen = clean_choice(picked, manifest.files.len())?;
            emit(Event::Chosen {
                files: chosen.len(),
                bytes: chosen
                    .iter()
                    .map(|&i| manifest.files[i as usize].size)
                    .sum(),
            });
            chosen
        }
        None => (0..manifest.files.len() as u32).collect(),
    };
    let selection = Selection {
        files: chosen,
        proxies_first: true,
    };
    let order = crate::order(&manifest, &selection);
    let total: u64 = order.iter().map(|&i| manifest.files[i as usize].size).sum();

    // Ce qui est déjà sur le disque (reprise) compte dès le départ, pour que
    // l'avancement ne recule jamais et soit le même chez l'émetteur.
    let already = {
        let manifest = manifest.clone();
        let order = order.clone();
        let base = layout.base.clone();
        tokio::task::spawn_blocking(move || crate::already_received(&manifest, &order, &base))
            .await?
    };
    let resumed: u64 = already.iter().map(|(_, bytes)| bytes).sum();

    // Assez de place à destination ? Vérifié avant d'annoncer la sélection :
    // l'émetteur garde son lien et attend une nouvelle tentative.
    let needed = total.saturating_sub(resumed);
    if let Some(free) = free_space(&options.dest).await {
        if lacks_space(needed, free) {
            let wanted = needed.saturating_add(SPACE_MARGIN);
            let message = format!(
                "espace insuffisant à destination : {} nécessaires, {} libres ({wanted} / {free} octets)",
                french_size(wanted),
                french_size(free)
            );
            return Err(Coded::new(ErrorCode::NoSpace, message)
                .with("need", wanted)
                .with("free", free)
                .into());
        }
    }
    send_msg(&mut send, &Message::Select(selection)).await?;

    let transfer_started = Instant::now();
    let mhl_started = chrono::Local::now();
    let received = Arc::new(AtomicU64::new(resumed));
    let verified = Arc::new(AtomicU64::new(0));
    let read: Counters = {
        let received = received.clone();
        let verified = verified.clone();
        Arc::new(move || {
            (
                received.load(Ordering::Relaxed),
                verified.load(Ordering::Relaxed),
            )
        })
    };
    let ticker = AbortOnDrop::new(spawn_progress(
        emit.clone(),
        read.clone(),
        total,
        conn.clone(),
    ));

    // Le flux de contrôle est partagé : `Status` régulier vers l'émetteur, puis
    // l'accusé. La tâche s'arrête d'elle-même (jamais en plein message).
    let control = Arc::new(tokio::sync::Mutex::new(send));
    let status_stop = Arc::new(AtomicBool::new(false));
    // Premier `Status` immédiat : l'émetteur affiche tout de suite le point de
    // reprise.
    let status_task = {
        let control = control.clone();
        let read = read.clone();
        let stop = status_stop.clone();
        AbortOnDrop::new(tokio::spawn(async move {
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let (received, verified) = read();
                let message = Message::Status { received, verified };
                {
                    let mut send = control.lock().await;
                    if send_msg(&mut send, &message).await.is_err() {
                        break;
                    }
                }
                tokio::time::sleep(STATUS_INTERVAL).await;
            }
        }))
    };
    let on_done: crate::OnFileDone = {
        let emit = emit.clone();
        let manifest = Arc::new(manifest.clone());
        Arc::new(move |done: &Received| {
            let size = manifest
                .files
                .get(done.index as usize)
                .map(|f| f.size)
                .unwrap_or(0);
            emit(Event::FileVerified {
                path: done.path.clone(),
                size,
                uncached: done.verified.uncached,
            });
        })
    };
    let on_failed: crate::OnFileFailed = {
        let emit = emit.clone();
        let manifest = Arc::new(manifest.clone());
        Arc::new(move |failed: &Failed| {
            let size = manifest
                .files
                .get(failed.index as usize)
                .map(|f| f.size)
                .unwrap_or(0);
            emit(Event::FileFailed {
                path: failed.path.clone(),
                size,
                reason: failed.reason,
                detail: failed.detail.clone(),
            });
        })
    };
    let result = crate::fetch(
        &conn,
        Arc::new(manifest.clone()),
        order,
        layout.base.clone(),
        options.parallel,
        already,
        received.clone(),
        verified.clone(),
        on_done,
        on_failed,
    )
    .await;
    drop(ticker);
    status_stop.store(true, Ordering::Relaxed);
    status_task.join().await;
    let delivery = result?;
    let results = &delivery.received;
    emit_progress(&emit, &read, total, &conn);
    let verified_bytes: u64 = results
        .iter()
        .map(|done| manifest.files[done.index as usize].size)
        .sum();

    // MHL 1.1 (xxHash64) dans le dossier reçu, pour les seuls fichiers
    // vérifiés. Aucun MHL si rien n'a pu être vérifié.
    emit(Event::Finalizing {
        step: "mhl".to_string(),
    });
    let finished = chrono::Local::now();
    let entries: Vec<MhlEntry> = results
        .iter()
        .map(|done| {
            let entry = &manifest.files[done.index as usize];
            MhlEntry {
                path: done.path.clone(),
                size: entry.size,
                modified_unix: entry.modified_unix,
                xxh64: done.verified.xxh64,
            }
        })
        .collect();
    let mhl_path = if entries.is_empty() {
        None
    } else {
        let mhl_name = lugus_store::mhl_file_name(&manifest.name, &finished);
        let path = write_mhl(
            &layout.base,
            &mhl_name,
            &entries,
            mhl_started,
            finished,
            TOOL_NAME,
        )
        .context("écriture du MHL")?;
        Some(path)
    };

    // Accusé de réception : empreinte BLAKE3 de la liste des hash.
    let blake_list: Vec<(String, lugus_core::protocol::Hash)> = results
        .iter()
        .map(|done| (done.path.clone(), done.verified.blake3))
        .collect();
    let (_, list_digest) = lugus_store::hash_list(&blake_list);
    let failed: Vec<FailedFile> = delivery
        .failed
        .iter()
        .map(|f| FailedFile {
            file: f.index,
            reason: f.reason,
        })
        .collect();
    let receipt = crate::make_receipt(
        results.len() as u32,
        verified_bytes,
        list_digest,
        failed,
        session.key(),
    );
    emit(Event::Finalizing {
        step: "receipt".to_string(),
    });
    {
        let mut send = control.lock().await;
        send_msg(&mut send, &Message::Receipt(receipt)).await?;
        send.finish().map_err(net_err)?;
    }

    emit(Event::Received {
        files: results.len(),
        bytes: verified_bytes,
        seconds: transfer_started.elapsed().as_secs_f64(),
        mhl: mhl_path
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        folder: layout.base.display().to_string(),
        path: current_path(&conn).code().to_string(),
        failed: delivery
            .failed
            .iter()
            .filter_map(|f| FailedEntry::of(&manifest, f.index, f.reason))
            .collect(),
    });

    // Attend que l'émetteur ait lu l'accusé et fermé son côté.
    let _ = tokio::time::timeout(LINGER, recv.read_to_end(0)).await;
    conn.close(0u32.into(), b"fin");
    beacon.close().await;
    finish_with(options.end_action, &emit);
    Ok(())
}

/// Espace libre à destination, `None` s'il ne peut pas être lu (certains
/// partages réseau) : la réception se fait alors sans ce contrôle.
async fn free_space(dest: &std::path::Path) -> Option<u64> {
    let dest = dest.to_path_buf();
    tokio::task::spawn_blocking(move || lugus_store::available_space(&dest).ok())
        .await
        .ok()
        .flatten()
}

/// `true` si `needed` octets, plus la marge, ne tiennent pas dans `free`.
pub fn lacks_space(needed: u64, free: u64) -> bool {
    needed.saturating_add(SPACE_MARGIN) > free
}

/// Taille lisible en français, en unités décimales comme l'interface :
/// « 412,3 Go ».
fn french_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["octets", "Ko", "Mo", "Go", "To"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} octets")
    } else {
        format!("{value:.1} {}", UNITS[unit]).replace('.', ",")
    }
}

/// Indices choisis : triés, sans doublon, tous valides, au moins un.
fn clean_choice(mut picked: Vec<u32>, count: usize) -> Result<Vec<u32>> {
    picked.sort_unstable();
    picked.dedup();
    if picked.is_empty() {
        return Err(Coded::new(ErrorCode::NothingChosen, "aucun fichier choisi").into());
    }
    if picked.iter().any(|&i| i as usize >= count) {
        bail!("choix de fichiers invalide");
    }
    Ok(picked)
}

fn manifest_event(manifest: &Manifest) -> Event {
    let count = |kind: FileKind| manifest.files.iter().filter(|f| f.kind == kind).count();
    Event::Manifest {
        name: manifest.name.clone(),
        files: manifest.files.len(),
        bytes: manifest.total_bytes(),
        originals: count(FileKind::Original),
        proxies: count(FileKind::Proxy),
        sidecars: count(FileKind::Sidecar),
    }
}

/// Erreur codée pour un refus de l'émetteur, avec son message français.
pub fn refusal(error: &ProtocolError) -> Coded {
    let message = describe(error);
    match *error {
        ProtocolError::WrongCode { remaining: 0 } => Coded::new(ErrorCode::CodeNoneLeft, message),
        ProtocolError::WrongCode { remaining } => {
            Coded::new(ErrorCode::CodeLeft, message).with("n", remaining)
        }
        ProtocolError::TooSoon { wait_secs } => {
            Coded::new(ErrorCode::TooSoon, message).with("s", wait_secs)
        }
        ProtocolError::CodeLocked => Coded::new(ErrorCode::Locked, message),
        ProtocolError::UnsupportedVersion { supported } => {
            Coded::new(ErrorCode::Version, message).with("version", supported)
        }
        ProtocolError::LinkExpired => Coded::new(ErrorCode::Expired, message),
        ProtocolError::Busy => Coded::new(ErrorCode::Busy, message),
        ProtocolError::BadMessage => Coded::new(ErrorCode::BadMessage, message),
        ProtocolError::SourceChanged => Coded::new(ErrorCode::SourceChanged, message),
        ProtocolError::FileUnavailable => Coded::new(ErrorCode::FileUnavailable, message),
    }
}

/// Événement d'erreur pour l'interface : le message complet (avec ses
/// causes), et le code et les paramètres de la première erreur codée trouvée.
pub fn error_event(error: &anyhow::Error) -> Event {
    let coded = error
        .downcast_ref::<Coded>()
        .or_else(|| error.chain().find_map(lugus_core::error::as_coded));
    Event::Error {
        message: format!("{error:#}"),
        code: coded.map(|c| c.code),
        params: coded.map(|c| c.params.clone()).unwrap_or_default(),
    }
}

/// Message d'erreur pour un refus de l'émetteur.
pub fn describe(error: &ProtocolError) -> String {
    match error {
        ProtocolError::WrongCode { remaining: 0 } => {
            "code incorrect, plus aucun essai : demandez un nouveau code à l'expéditeur".to_string()
        }
        ProtocolError::WrongCode { remaining } => {
            format!("code incorrect, {remaining} essai(s) restant(s)")
        }
        ProtocolError::TooSoon { wait_secs } => {
            format!("trop tôt après un essai raté, réessayez dans {wait_secs} s")
        }
        ProtocolError::CodeLocked => {
            "ce code est bloqué : demandez un nouveau code à l'expéditeur".to_string()
        }
        ProtocolError::UnsupportedVersion { supported } => {
            format!("version incompatible, l'expéditeur utilise lugus/{supported}")
        }
        ProtocolError::LinkExpired => "ce lien a expiré".to_string(),
        ProtocolError::Busy => "l'expéditeur est occupé, réessayez plus tard".to_string(),
        ProtocolError::BadMessage => "l'expéditeur a refusé un message mal formé".to_string(),
        ProtocolError::SourceChanged => {
            "un fichier a changé chez l'expéditeur depuis la création du lien".to_string()
        }
        ProtocolError::FileUnavailable => "un fichier est illisible chez l'expéditeur".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Commun
// ---------------------------------------------------------------------------

/// Tâche de fond liée à la session : annulée quand la session s'arrête, même
/// brutalement (bouton Arrêter). Sans cela, une tâche lancée par `tokio::spawn`
/// survivrait à la session et continuerait d'envoyer d'anciens chiffres.
struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    fn new(handle: tokio::task::JoinHandle<()>) -> Self {
        Self(Some(handle))
    }

    /// Attend la fin normale de la tâche.
    async fn join(mut self) {
        if let Some(handle) = self.0.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Lit les compteurs (octets transférés, octets vérifiés).
type Counters = Arc<dyn Fn() -> (u64, u64) + Send + Sync>;

fn spawn_progress(
    emit: Emit,
    read: Counters,
    total: u64,
    conn: Connection,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(PROGRESS_INTERVAL);
        loop {
            interval.tick().await;
            emit_progress(&emit, &read, total, &conn);
        }
    })
}

fn emit_progress(emit: &Emit, read: &Counters, total: u64, conn: &Connection) {
    let (done, verified) = read();
    emit(Event::Progress {
        done,
        verified,
        total,
        path: current_path(conn).code().to_string(),
    });
}

fn finish_with(action: EndAction, emit: &Emit) {
    if action == EndAction::Nothing {
        return;
    }
    emit(Event::EndAction { action });
    if let Err(err) = power::perform(action) {
        emit(Event::Error {
            message: format!("action de fin impossible : {err}"),
            code: None,
            params: BTreeMap::new(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code_of(event: Event) -> (Option<ErrorCode>, BTreeMap<String, String>, String) {
        match event {
            Event::Error {
                code,
                params,
                message,
            } => (code, params, message),
            other => panic!("erreur attendue, reçu {other:?}"),
        }
    }

    #[test]
    fn coded_errors_are_found_behind_contexts() {
        // Code en cause première, sous un contexte sans code.
        let err = anyhow::Error::from(refusal(&ProtocolError::WrongCode { remaining: 2 }))
            .context("poignée de main");
        let (code, params, message) = code_of(error_event(&err));
        assert_eq!(code, Some(ErrorCode::CodeLeft));
        assert_eq!(params.get("n").map(String::as_str), Some("2"));
        assert!(message.starts_with("poignée de main: code incorrect, 2 essai"));

        // Code en contexte, au-dessus d'une erreur réseau sans code.
        let err = anyhow::anyhow!("délai dépassé")
            .context(Coded::new(ErrorCode::NotFound, "émetteur introuvable"));
        assert_eq!(code_of(error_event(&err)).0, Some(ErrorCode::NotFound));

        // Code rangé dans une erreur disque, sous un contexte.
        let io = Coded::new(ErrorCode::Hash, "bloc altéré")
            .with("path", "A001/clip.mov")
            .into_io(std::io::ErrorKind::InvalidData);
        let err = anyhow::Error::from(io).context("écriture de A001/clip.mov");
        let (code, params, _) = code_of(error_event(&err));
        assert_eq!(code, Some(ErrorCode::Hash));
        assert_eq!(
            params.get("path").map(String::as_str),
            Some("A001/clip.mov")
        );

        // Rien de codé : seulement le message.
        let (code, params, message) = code_of(error_event(&anyhow::anyhow!("autre chose")));
        assert_eq!(
            (code, params.is_empty(), message.as_str()),
            (None, true, "autre chose")
        );
    }

    #[test]
    fn every_refusal_has_a_code() {
        let cases = [
            (
                ProtocolError::WrongCode { remaining: 0 },
                ErrorCode::CodeNoneLeft,
            ),
            (
                ProtocolError::WrongCode { remaining: 1 },
                ErrorCode::CodeLeft,
            ),
            (ProtocolError::TooSoon { wait_secs: 30 }, ErrorCode::TooSoon),
            (ProtocolError::CodeLocked, ErrorCode::Locked),
            (
                ProtocolError::UnsupportedVersion { supported: 2 },
                ErrorCode::Version,
            ),
            (ProtocolError::LinkExpired, ErrorCode::Expired),
            (ProtocolError::Busy, ErrorCode::Busy),
            (ProtocolError::BadMessage, ErrorCode::BadMessage),
            (ProtocolError::SourceChanged, ErrorCode::SourceChanged),
            (ProtocolError::FileUnavailable, ErrorCode::FileUnavailable),
        ];
        for (error, code) in cases {
            let coded = refusal(&error);
            assert_eq!(coded.code, code);
            // Le message français ne change pas.
            assert_eq!(coded.message(), describe(&error));
        }
        assert_eq!(
            refusal(&ProtocolError::TooSoon { wait_secs: 30 })
                .params
                .get("s")
                .map(String::as_str),
            Some("30")
        );
    }

    #[test]
    fn space_check_keeps_a_margin() {
        let gb = 1_000_000_000;
        assert!(!lacks_space(100 * gb, 200 * gb));
        assert!(lacks_space(200 * gb, 200 * gb));
        assert!(lacks_space(200 * gb - SPACE_MARGIN + 1, 200 * gb));
        assert!(!lacks_space(200 * gb - SPACE_MARGIN, 200 * gb));
        // Reprise complète : rien à écrire, toujours accepté s'il reste la marge.
        assert!(!lacks_space(0, SPACE_MARGIN));
        assert!(lacks_space(u64::MAX, 0));
    }

    #[test]
    fn sizes_are_written_in_french() {
        assert_eq!(french_size(512), "512 octets");
        assert_eq!(french_size(412_300_000_000), "412,3 Go");
        assert_eq!(french_size(1_500_000_000_000), "1,5 To");
    }

    #[test]
    fn choice_is_cleaned() {
        assert_eq!(clean_choice(vec![3, 1, 3, 0], 4).unwrap(), vec![0, 1, 3]);
        assert!(clean_choice(vec![], 4).is_err());
        assert!(clean_choice(vec![1, 4], 4).is_err());
    }
}
