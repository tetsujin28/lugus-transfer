//! Transfert des fichiers, une fois la poignée de main réussie.
//!
//! - **Émetteur** (`serve`) : accepte un flux par fichier demandé, lit le
//!   fichier par blocs de 4 Mio, calcule le BLAKE3 de chaque bloc et du fichier
//!   entier, et les envoie avec les données. Plusieurs fichiers sont servis en
//!   parallèle. S'arrête à la réception de l'accusé.
//! - **Récepteur** (`fetch`) : plusieurs fichiers à la fois, écriture vérifiée
//!   et reprise par `lugus_store::incoming`, relecture finale du disque.
//!   Un fichier en échec (changé chez l'émetteur, déjà présent et différent,
//!   relecture qui ne correspond pas) n'arrête pas les autres : il est noté et
//!   la livraison continue. Une coupure réseau ou une erreur d'écriture sur le
//!   disque arrête au contraire toute la session, qui pourra reprendre.
//!
//! Reprise rapide, tant que les applications restent ouvertes :
//! - l'émetteur garde l'état du hash de chaque fichier tous les 1 Gio, et son
//!   hash complet une fois lu en entier (`HashMemo`). Une reprise ne relit
//!   que depuis le dernier point mémorisé, et un fichier déjà livré n'est pas
//!   relu du tout ;
//! - le destinataire se souvient des fichiers déjà relus et vérifiés sur son
//!   disque (`remember`, `recall`) : à la reprise, ils ne sont pas relus,
//!   sauf si leur taille ou leur date a changé. Après un redémarrage, tout
//!   est relu comme avant.
//!
//! L'intégrité en route est déjà garantie par QUIC (chiffrement authentifié).
//! Les hash servent à vérifier ce qui est réellement écrit sur le disque et à
//! reprendre un transfert interrompu sans doute possible.
//!
//! Les sessions complètes (poignée de main, événements, anti-veille, mode
//! Noctiluca) sont dans le module `session`.

pub mod power;
pub mod session;
pub mod throttle;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use anyhow::{anyhow, bail, Context, Result};
use lugus_core::protocol::{
    FailReason, FailedFile, FileKind, Hash, Manifest, Message, ProtocolError, Receipt, Selection,
    BLOCK_SIZE,
};
use lugus_noctiluca::{
    net_err, recv_msg, send_msg, Connection, RecvStream, SendStream, HANDSHAKE_MAX_LEN,
};
use lugus_store::incoming::{hash_file, Incoming, Opened, Verified};
use lugus_store::SourcePart;
use tokio::task::{spawn_blocking, JoinSet};

/// Nombre de fichiers reçus en parallèle par défaut.
pub const DEFAULT_PARALLEL_FILES: usize = 4;

// ---------------------------------------------------------------------------
// Émetteur
// ---------------------------------------------------------------------------

/// Une source à envoyer : un fichier ou un dossier, ou seulement certains de
/// ses éléments (`only`, chemins relatifs au dossier, séparateur `/`).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct SourceSpec {
    pub path: PathBuf,
    #[serde(default)]
    pub only: Option<Vec<String>>,
}

/// Contenu proposé par l'émetteur : le manifeste, les dossiers où le lire et,
/// pour chaque fichier, ce qui est déjà connu de son hash.
pub struct Source {
    parts: Vec<SourcePart>,
    manifest: Manifest,
    hashes: Vec<Mutex<HashMemo>>,
}

/// Intervalle entre deux états mémorisés du hash d'un fichier : une reprise
/// relit au plus cette quantité avant de renvoyer des données.
pub const CHECKPOINT_EVERY: u64 = 256 * BLOCK_SIZE;

/// Ce que l'émetteur sait du hash BLAKE3 complet d'un fichier, pour ne pas le
/// relire depuis le début à chaque reprise. Valable tant que le fichier n'a pas
/// changé (taille et date vérifiées à chaque ouverture).
#[derive(Clone)]
pub struct HashMemo {
    every: u64,
    /// Hash complet, une fois le fichier lu en entier.
    full: Option<Hash>,
    /// États du hash après les `n` premiers octets, `n` multiple de `every`,
    /// par ordre croissant.
    checkpoints: Vec<(u64, blake3::Hasher)>,
}

impl HashMemo {
    pub fn new(every: u64) -> Self {
        assert!(every > 0 && every % BLOCK_SIZE == 0);
        Self {
            every,
            full: None,
            checkpoints: Vec::new(),
        }
    }

    pub fn full(&self) -> Option<Hash> {
        self.full
    }

    /// Point de départ de la lecture pour une reprise à `offset` : le dernier
    /// état mémorisé avant `offset`, sinon le début du fichier.
    pub fn start_for(&self, offset: u64) -> (u64, blake3::Hasher) {
        self.checkpoints
            .iter()
            .rev()
            .find(|(at, _)| *at <= offset)
            .map(|(at, state)| (*at, state.clone()))
            .unwrap_or_else(|| (0, blake3::Hasher::new()))
    }

    /// À appeler après chaque bloc lu : mémorise l'état quand `position`
    /// (octets déjà hachés) tombe sur un multiple de l'intervalle.
    pub fn note(&mut self, position: u64, state: &blake3::Hasher) {
        if position == 0 || position % self.every != 0 {
            return;
        }
        if let Err(at) = self
            .checkpoints
            .binary_search_by_key(&position, |(p, _)| *p)
        {
            self.checkpoints.insert(at, (position, state.clone()));
        }
    }

    /// Fichier lu en entier : le hash complet suffit, les états intermédiaires
    /// ne servent plus.
    pub fn finish(&mut self, full: Hash) {
        self.full = Some(full);
        self.checkpoints.clear();
    }
}

impl Source {
    pub fn new(path: &Path) -> std::io::Result<Self> {
        Self::with_selection(path, None)
    }

    /// Comme `new`, en ne proposant que les chemins `only` (relatifs au dossier,
    /// séparateur `/`) s'ils sont donnés. Seuls les éléments concernés sont
    /// relus, pas tout le dossier.
    pub fn with_selection(path: &Path, only: Option<&[String]>) -> std::io::Result<Self> {
        Self::from_specs(&[SourceSpec {
            path: path.to_path_buf(),
            only: only.map(<[String]>::to_vec),
        }])
    }

    /// Une ou plusieurs sources, qui peuvent venir de disques ou de dossiers
    /// différents (voir `lugus_store::combine` pour la disposition à l'arrivée).
    pub fn from_specs(specs: &[SourceSpec]) -> std::io::Result<Self> {
        let mut scanned = Vec::new();
        for spec in specs {
            let manifest = match &spec.only {
                Some(only) => {
                    let parts =
                        lugus_store::scan_parts(&spec.path, &lugus_store::top_levels(only))?;
                    lugus_store::keep_only(parts, only)?
                }
                None => lugus_store::scan(&spec.path)?,
            };
            scanned.push((manifest, lugus_store::source_root(&spec.path)?));
        }
        let (manifest, parts) = lugus_store::combine(scanned)?;
        let hashes = manifest
            .files
            .iter()
            .map(|_| Mutex::new(HashMemo::new(CHECKPOINT_EVERY)))
            .collect();
        Ok(Self {
            parts,
            manifest,
            hashes,
        })
    }

    fn memo(&self, file: usize) -> std::sync::MutexGuard<'_, HashMemo> {
        self.hashes[file].lock().expect("verrou empoisonné")
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Où lire un fichier du manifeste sur le disque de l'émetteur.
    fn path_of(&self, entry: &lugus_core::protocol::FileEntry) -> PathBuf {
        let part = self
            .parts
            .iter()
            .find(|p| !p.prefix.is_empty() && entry.path.starts_with(&p.prefix))
            .or_else(|| self.parts.first())
            .expect("au moins une source");
        let relative = entry.path.strip_prefix(&part.prefix).unwrap_or(&entry.path);
        lugus_store::join_relative(&part.root, relative)
    }
}

/// Avancement annoncé par le récepteur (messages `Status`).
#[derive(Debug, Default)]
pub struct PeerProgress {
    pub received: AtomicU64,
    pub verified: AtomicU64,
}

/// Sert les fichiers demandés jusqu'à la réception de l'accusé, qui est
/// vérifié avec la clé de session. `sent` compte les octets envoyés, `peer`
/// reçoit l'avancement annoncé par le récepteur.
pub async fn serve(
    conn: Connection,
    source: Arc<Source>,
    mut control: RecvStream,
    session_key: [u8; 32],
    sent: Arc<AtomicU64>,
    peer: Arc<PeerProgress>,
) -> Result<Receipt> {
    // Lecture du flux de contrôle dans sa propre tâche : une lecture interrompue
    // par `select!` perdrait des octets. Les `Status` mettent `peer` à jour ;
    // le premier autre message (l'accusé, normalement) termine la tâche.
    let mut receipt_task = tokio::spawn(async move {
        loop {
            match recv_msg(&mut control, HANDSHAKE_MAX_LEN).await? {
                Message::Status { received, verified } => {
                    peer.received.store(received, Ordering::Relaxed);
                    peer.verified.store(verified, Ordering::Relaxed);
                }
                other => return Ok::<Message, anyhow::Error>(other),
            }
        }
    });
    let mut files = JoinSet::new();

    let message = loop {
        tokio::select! {
            result = &mut receipt_task => {
                break result.map_err(|e| anyhow!("lecture de l'accusé interrompue : {e}"))??;
            }
            stream = conn.accept_bi() => {
                let (send, recv) = stream.map_err(lugus_noctiluca::lost)?;
                let source = source.clone();
                let sent = sent.clone();
                files.spawn(async move {
                    // Les erreurs sont signalées au récepteur sur le flux du fichier.
                    let _ = serve_file(send, recv, source, sent).await;
                });
            }
        }
    };

    let receipt = match message {
        Message::Receipt(receipt) => receipt,
        other => bail!("accusé de réception attendu, reçu : {other:?}"),
    };
    if !verify_receipt(&receipt, &session_key) {
        bail!("accusé de réception non authentique");
    }
    files.abort_all();
    Ok(receipt)
}

async fn serve_file(
    mut send: SendStream,
    mut recv: RecvStream,
    source: Arc<Source>,
    sent: Arc<AtomicU64>,
) -> Result<()> {
    let Message::Request { file, offset } = recv_msg(&mut recv, HANDSHAKE_MAX_LEN).await? else {
        return refuse(&mut send, ProtocolError::BadMessage).await;
    };
    let Some(entry) = source.manifest.files.get(file as usize) else {
        return refuse(&mut send, ProtocolError::BadMessage).await;
    };
    if offset > entry.size || (offset % BLOCK_SIZE != 0 && offset != entry.size) {
        return refuse(&mut send, ProtocolError::BadMessage).await;
    }

    let path = source.path_of(entry);
    let Ok(reader) = tokio::fs::File::open(&path).await else {
        return refuse(&mut send, ProtocolError::FileUnavailable).await;
    };
    // Même taille et même date que dans le manifeste : sinon le fichier a
    // changé, et ce que l'on sait de son hash ne vaut plus.
    match reader.metadata().await {
        Ok(metadata)
            if metadata.len() == entry.size
                && (entry.modified_unix.is_none()
                    || lugus_store::modified_unix(&metadata) == entry.modified_unix) => {}
        _ => return refuse(&mut send, ProtocolError::SourceChanged).await,
    }

    let index = file as usize;
    // Fichier déjà lu en entier dans cette session et seulement son hash
    // demandé (il est déjà complet chez le destinataire) : rien à relire.
    let known = source.memo(index).full();
    if let (Some(full_hash), true) = (known, offset == entry.size) {
        send_msg(
            &mut send,
            &Message::FileDone {
                full_hash: Some(full_hash),
            },
        )
        .await?;
        send.finish().map_err(net_err)?;
        return Ok(());
    }

    // Le hash complet couvre tout le fichier : on repart du dernier état
    // mémorisé avant `offset` (ou du début), et seuls les blocs à partir de
    // `offset` sont envoyés. Lecture et hash se font dans un fil à part, en
    // avance sur l'envoi : le disque, le processeur et le réseau travaillent
    // en même temps, et les fils réseau ne sont pas bloqués par le hash.
    let (start, full) = source.memo(index).start_for(offset);
    let file = reader.into_std().await;
    let (blocks_tx, mut blocks) = tokio::sync::mpsc::channel(READ_AHEAD);
    let reading = {
        let source = source.clone();
        let size = entry.size;
        tokio::task::spawn_blocking(move || {
            read_blocks(file, &source, index, start, offset, size, full, &blocks_tx)
        })
    };
    while let Some(ReadBlock {
        position,
        data,
        hash,
    }) = blocks.recv().await
    {
        let len = data.len();
        let header = Message::Block {
            offset: position,
            len: len as u32,
            hash,
        };
        send_msg(&mut send, &header).await?;
        send.write_all(&data).await.map_err(net_err)?;
        sent.fetch_add(len as u64, Ordering::Relaxed);
        // Limite de débit de cette machine (Réglages).
        throttle::THROTTLE.pace(len as u64).await;
    }
    let full_hash = match reading.await? {
        Ok(full_hash) => full_hash,
        Err(ReadEnd::Seek) => return refuse(&mut send, ProtocolError::FileUnavailable).await,
        Err(ReadEnd::Read) => return refuse(&mut send, ProtocolError::SourceChanged).await,
        Err(ReadEnd::Stopped) => bail!("{} : lecture interrompue", entry.path),
    };
    source.memo(index).finish(full_hash);
    let done = Message::FileDone {
        full_hash: Some(full_hash),
    };
    send_msg(&mut send, &done).await?;
    send.finish().map_err(net_err)?;
    Ok(())
}

/// Blocs lus d'avance par le fil de lecture : 2, soit 8 Mio par fichier.
const READ_AHEAD: usize = 2;

/// Un bloc lu, prêt à partir, avec son hash.
struct ReadBlock {
    position: u64,
    data: Vec<u8>,
    hash: Hash,
}

/// Pourquoi la lecture s'est arrêtée avant la fin.
#[derive(Debug, PartialEq, Eq)]
enum ReadEnd {
    /// Impossible de se placer au point de reprise.
    Seek,
    /// Lecture impossible : le fichier a changé ou n'est plus lisible.
    Read,
    /// Plus personne pour envoyer les blocs (connexion fermée).
    Stopped,
}

/// Lit `file` de `start` à `size` par blocs, met à jour le hash complet
/// (`full`, état après `start` octets) et ses points de reprise, et passe à
/// `out` les blocs à partir de `offset`, avec leur hash. Rend le hash complet.
#[allow(clippy::too_many_arguments)]
fn read_blocks(
    mut file: std::fs::File,
    source: &Source,
    index: usize,
    start: u64,
    offset: u64,
    size: u64,
    mut full: blake3::Hasher,
    out: &tokio::sync::mpsc::Sender<ReadBlock>,
) -> std::result::Result<Hash, ReadEnd> {
    use std::io::{Read, Seek, SeekFrom};

    if start > 0 {
        file.seek(SeekFrom::Start(start))
            .map_err(|_| ReadEnd::Seek)?;
    }
    // Tampon réutilisé pour la partie seulement hachée (avant `offset`).
    let mut scratch = Vec::new();
    let mut position = start;
    while position < size {
        let len = BLOCK_SIZE.min(size - position) as usize;
        let sending = position >= offset;
        let mut data = if sending {
            vec![0u8; len]
        } else {
            scratch.resize(len, 0);
            std::mem::take(&mut scratch)
        };
        file.read_exact(&mut data).map_err(|_| ReadEnd::Read)?;
        full.update(&data);
        source.memo(index).note(position + len as u64, &full);
        if sending {
            let hash = *blake3::hash(&data).as_bytes();
            out.blocking_send(ReadBlock {
                position,
                data,
                hash,
            })
            .map_err(|_| ReadEnd::Stopped)?;
        } else {
            scratch = data;
        }
        position += len as u64;
    }
    Ok(*full.finalize().as_bytes())
}

async fn refuse(send: &mut SendStream, error: ProtocolError) -> Result<()> {
    send_msg(send, &Message::Error(error)).await?;
    send.finish().map_err(net_err)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Récepteur
// ---------------------------------------------------------------------------

/// Fichier reçu et vérifié : indice et chemin relatif dans le manifeste, et
/// résultat de la relecture du disque.
#[derive(Debug, Clone)]
pub struct Received {
    pub index: u32,
    pub path: String,
    pub verified: Verified,
}

/// Fichier choisi qui n'a pas pu être livré. `detail` est le message
/// d'origine du moteur, pour le journal.
#[derive(Debug, Clone)]
pub struct Failed {
    pub index: u32,
    pub path: String,
    pub reason: FailReason,
    pub detail: String,
}

/// Bilan d'une réception : fichiers vérifiés et fichiers en échec.
#[derive(Debug, Default)]
pub struct Delivery {
    pub received: Vec<Received>,
    pub failed: Vec<Failed>,
}

/// Issue de la réception d'un fichier.
enum Outcome {
    Done(Received),
    Failed(Failed),
}

/// Appelé à chaque fichier vérifié.
pub type OnFileDone = Arc<dyn Fn(&Received) + Send + Sync>;

/// Appelé à chaque fichier en échec.
pub type OnFileFailed = Arc<dyn Fn(&Failed) + Send + Sync>;

/// Ordre de demande des fichiers : la sélection, avec les proxys puis les
/// fichiers annexes avant les originaux si demandé.
pub fn order(manifest: &Manifest, selection: &Selection) -> Vec<u32> {
    let mut order: Vec<u32> = selection
        .files
        .iter()
        .copied()
        .filter(|&i| (i as usize) < manifest.files.len())
        .collect();
    if selection.proxies_first {
        let rank = |i: &u32| match manifest.files[*i as usize].kind {
            FileKind::Proxy => 0,
            FileKind::Sidecar => 1,
            FileKind::Original => 2,
        };
        order.sort_by_key(rank);
    }
    order
}

/// Octets déjà présents à destination pour chaque fichier de `order`, lus sans
/// rien modifier (indice dans le manifeste, octets). Leur somme est le point de
/// départ du compteur `received` de `fetch`.
pub fn already_received(manifest: &Manifest, order: &[u32], base: &Path) -> Vec<(u32, u64)> {
    order
        .iter()
        .filter_map(|&i| {
            let entry = manifest.files.get(i as usize)?;
            Some((i, lugus_store::incoming::resume_point(base, entry)))
        })
        .collect()
}

/// Reçoit les fichiers dans `base`, `parallel` à la fois. `received` doit déjà
/// contenir la somme de `already` (voir `already_received`) : chaque fichier
/// corrige ensuite l'écart avec ce qu'il trouve réellement sur le disque, pour
/// que le compteur ne recule jamais à la reprise.
///
/// Un fichier en échec est compté comme traité dans `received` (la barre de
/// transfert va au bout) mais jamais dans `verified`. Les autres fichiers
/// continuent. Seule une erreur de réseau ou de disque arrête tout.
#[allow(clippy::too_many_arguments)]
pub async fn fetch(
    conn: &Connection,
    manifest: Arc<Manifest>,
    order: Vec<u32>,
    base: PathBuf,
    parallel: usize,
    already: Vec<(u32, u64)>,
    received: Arc<AtomicU64>,
    verified: Arc<AtomicU64>,
    on_done: OnFileDone,
    on_failed: OnFileFailed,
) -> Result<Delivery> {
    let already: Arc<HashMap<u32, u64>> = Arc::new(already.into_iter().collect());
    let queue = Arc::new(Mutex::new(VecDeque::from(order)));
    let results = Arc::new(Mutex::new(Delivery::default()));
    let mut workers = JoinSet::new();

    for _ in 0..parallel.max(1) {
        let conn = conn.clone();
        let manifest = manifest.clone();
        let queue = queue.clone();
        let results = results.clone();
        let base = base.clone();
        let received = received.clone();
        let verified = verified.clone();
        let on_done = on_done.clone();
        let on_failed = on_failed.clone();
        let already = already.clone();
        workers.spawn(async move {
            while let Some(index) = next_job(&queue) {
                let counted = already.get(&index).copied().unwrap_or(0);
                let outcome = fetch_file(
                    &conn, &manifest, index, &base, counted, &received, &verified,
                )
                .await?;
                match outcome {
                    Outcome::Done(done) => {
                        on_done(&done);
                        results
                            .lock()
                            .expect("verrou empoisonné")
                            .received
                            .push(done);
                    }
                    Outcome::Failed(failed) => {
                        on_failed(&failed);
                        results
                            .lock()
                            .expect("verrou empoisonné")
                            .failed
                            .push(failed);
                    }
                }
            }
            Ok::<(), anyhow::Error>(())
        });
    }

    while let Some(result) = workers.join_next().await {
        // Erreur de réseau ou de disque : le retour anticipé arrête les autres
        // fichiers, la session pourra reprendre.
        result.map_err(|e| anyhow!("tâche de réception interrompue : {e}"))??;
    }

    let mut results = std::mem::take(&mut *results.lock().expect("verrou empoisonné"));
    // Bilan dans l'ordre du manifeste, quel que soit l'ordre d'arrivée.
    results.received.sort_by_key(|r| r.index);
    results.failed.sort_by_key(|f| f.index);
    Ok(results)
}

fn next_job(queue: &Mutex<VecDeque<u32>>) -> Option<u32> {
    queue.lock().expect("verrou empoisonné").pop_front()
}

/// Ajoute `actual` au compteur et retire `counted` (déjà compté au départ),
/// dans cet ordre pour ne jamais passer sous zéro.
fn settle(received: &AtomicU64, actual: u64, counted: u64) {
    received.fetch_add(actual, Ordering::Relaxed);
    let current = received.load(Ordering::Relaxed);
    received.fetch_sub(counted.min(current), Ordering::Relaxed);
}

/// Raison d'un refus de l'émetteur qui ne concerne que ce fichier, ou `None`
/// si le refus doit arrêter la session.
fn refusal_reason(error: &ProtocolError) -> Option<FailReason> {
    match error {
        ProtocolError::SourceChanged => Some(FailReason::SourceChanged),
        ProtocolError::FileUnavailable => Some(FailReason::SourceUnreadable),
        _ => None,
    }
}

/// Un fichier en échec compte comme traité : ce qu'il a déjà ajouté à
/// `received` (`counted`) est complété jusqu'à sa taille.
fn fail(
    received: &AtomicU64,
    counted: u64,
    index: u32,
    entry: &lugus_core::protocol::FileEntry,
    reason: FailReason,
    detail: String,
) -> Outcome {
    settle(received, entry.size, counted);
    Outcome::Failed(Failed {
        index,
        path: entry.path.clone(),
        reason,
        detail,
    })
}

// ---------------------------------------------------------------------------
// Fichiers occupés
// ---------------------------------------------------------------------------

/// Fichiers de destination en cours d'écriture ou de vérification dans ce
/// processus. Après un arrêt, une vérification lancée par l'ancienne session
/// peut encore tourner : la nouvelle session attend qu'elle se termine avant de
/// rouvrir le même fichier.
static BUSY: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Réservation d'un fichier de destination, libérée quand elle est détruite.
/// Elle accompagne chaque travail bloquant sur ce fichier, pour n'être libérée
/// qu'à la fin réelle de l'écriture ou de la vérification.
pub struct Busy(PathBuf);

impl Busy {
    pub fn try_take(path: &Path) -> Option<Busy> {
        let mut busy = BUSY.lock().expect("verrou empoisonné");
        if busy.iter().any(|p| p == path) {
            return None;
        }
        busy.push(path.to_path_buf());
        Some(Busy(path.to_path_buf()))
    }

    pub async fn take(path: &Path) -> Busy {
        loop {
            if let Some(busy) = Busy::try_take(path) {
                return busy;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        if let Ok(mut busy) = BUSY.lock() {
            busy.retain(|p| p != &self.0);
        }
    }
}

// ---------------------------------------------------------------------------
// Fichiers déjà vérifiés
// ---------------------------------------------------------------------------

/// Fichier relu et vérifié sur le disque de destination dans ce processus,
/// avec sa taille et sa date au moment de la vérification.
struct Known {
    len: u64,
    modified: Option<SystemTime>,
    verified: Verified,
}

/// Fichiers déjà relus et vérifiés depuis l'ouverture de l'application. Une
/// reprise ne les relit pas, sauf si leur taille ou leur date a changé.
static VERIFIED: LazyLock<Mutex<HashMap<PathBuf, Known>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Note qu'un fichier vient d'être relu et vérifié sur le disque.
pub fn remember(path: &Path, verified: Verified) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    let known = Known {
        len: metadata.len(),
        modified: metadata.modified().ok(),
        verified,
    };
    VERIFIED
        .lock()
        .expect("verrou empoisonné")
        .insert(path.to_path_buf(), known);
}

/// Résultat d'une vérification déjà faite sur ce fichier, s'il n'a changé ni
/// de taille ni de date depuis. Sans date lisible, on relit.
pub fn recall(path: &Path) -> Option<Verified> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    let verified = VERIFIED.lock().expect("verrou empoisonné");
    let known = verified.get(path)?;
    (known.len == metadata.len() && known.modified == Some(modified)).then_some(known.verified)
}

fn destination(base: &Path, entry_path: &str) -> PathBuf {
    let mut path = base.to_path_buf();
    for part in entry_path.split('/') {
        path.push(part);
    }
    path
}

async fn fetch_file(
    conn: &Connection,
    manifest: &Manifest,
    index: u32,
    base: &Path,
    counted: u64,
    received: &AtomicU64,
    verified: &Arc<AtomicU64>,
) -> Result<Outcome> {
    let entry = manifest
        .files
        .get(index as usize)
        .context("indice de fichier invalide")?
        .clone();

    let busy = Busy::take(&destination(base, &entry.path)).await;
    let (opened, busy) = {
        let base = base.to_path_buf();
        let entry = entry.clone();
        spawn_blocking(move || (Incoming::open(&base, &entry), busy)).await?
    };
    let opened = match opened {
        Ok(opened) => opened,
        // Un fichier du même nom avec une autre taille : on ne l'écrase pas.
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            drop(busy);
            let reason = FailReason::ExistsDifferent;
            return Ok(fail(
                received,
                counted,
                index,
                &entry,
                reason,
                err.to_string(),
            ));
        }
        Err(err) => return Err(err.into()),
    };

    let (mut send, mut recv) = conn.open_bi().await.map_err(net_err)?;

    match opened {
        Opened::Present(path) => {
            settle(received, entry.size, counted);
            // Déjà là : on demande seulement le hash de la source pour comparer.
            let request = Message::Request {
                file: index,
                offset: entry.size,
            };
            send_msg(&mut send, &request).await?;
            send.finish().map_err(net_err)?;
            // Ici, `received` compte déjà tout le fichier.
            let source_hash = match expect_done(&mut recv, &entry.path).await? {
                Done::Hash(hash) => hash,
                Done::Refused(reason, detail) => {
                    return Ok(fail(received, entry.size, index, &entry, reason, detail));
                }
            };
            let reread = verified.clone();
            let size = entry.size;
            let local = spawn_blocking(move || {
                let _busy = busy;
                // Déjà relu et vérifié depuis l'ouverture de l'application :
                // pas besoin de le relire.
                if let Some(known) = recall(&path) {
                    reread.fetch_add(size, Ordering::Relaxed);
                    return Ok(known);
                }
                let local = hash_file(&path, Some(&reread))?;
                remember(&path, local);
                Ok::<Verified, std::io::Error>(local)
            })
            .await??;
            if source_hash != Some(local.blake3) {
                // Le fichier relu n'est pas celui de la source : il ne compte
                // pas comme vérifié.
                unverify(verified, entry.size);
                let detail = format!(
                    "{} existe déjà à destination mais diffère de la source",
                    entry.path
                );
                let reason = FailReason::ExistsDifferent;
                return Ok(fail(received, entry.size, index, &entry, reason, detail));
            }
            Ok(Outcome::Done(Received {
                index,
                path: entry.path,
                verified: local,
            }))
        }
        Opened::Partial(mut incoming) => {
            let mut busy = busy;
            let offset = incoming.offset();
            settle(received, offset, counted);
            // Ce que ce fichier a ajouté à `received` jusqu'ici.
            let mut counted = offset;
            send_msg(
                &mut send,
                &Message::Request {
                    file: index,
                    offset,
                },
            )
            .await?;
            send.finish().map_err(net_err)?;

            loop {
                match recv_msg(&mut recv, HANDSHAKE_MAX_LEN).await? {
                    Message::Block { offset, len, hash } => {
                        if u64::from(len) > BLOCK_SIZE {
                            bail!("{} : bloc trop grand", entry.path);
                        }
                        let mut data = vec![0u8; len as usize];
                        recv.read_exact(&mut data).await.map_err(net_err)?;
                        let (back, held, result) = spawn_blocking(move || {
                            let result = incoming.write_block(offset, &data, &hash);
                            (incoming, busy, result)
                        })
                        .await?;
                        incoming = back;
                        busy = held;
                        result.with_context(|| format!("écriture de {}", entry.path))?;
                        received.fetch_add(u64::from(len), Ordering::Relaxed);
                        counted += u64::from(len);
                        // Limite de débit de cette machine (Réglages) : lire
                        // moins vite fait ralentir l'émetteur.
                        throttle::THROTTLE.pace(u64::from(len)).await;
                    }
                    Message::FileDone { full_hash } => {
                        let reread = verified.clone();
                        let result = spawn_blocking(move || {
                            let _busy = busy;
                            let final_path = incoming.final_path().to_path_buf();
                            let result = incoming.finish(full_hash, Some(&reread));
                            if let Ok(done) = &result {
                                remember(&final_path, *done);
                            }
                            result
                        })
                        .await?;
                        return match result {
                            Ok(result) => Ok(Outcome::Done(Received {
                                index,
                                path: entry.path,
                                verified: result,
                            })),
                            // La relecture ne correspond pas à la source : le
                            // journal est effacé, une nouvelle livraison
                            // reprendra ce fichier depuis le début.
                            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                                let detail = format!("vérification de {} : {err}", entry.path);
                                let reason = FailReason::VerifyFailed;
                                Ok(fail(received, counted, index, &entry, reason, detail))
                            }
                            // Disque débranché, illisible… : toute la session s'arrête.
                            Err(err) => Err(anyhow::Error::new(err)
                                .context(format!("vérification de {}", entry.path))),
                        };
                    }
                    Message::Error(error) => {
                        let detail = format!("{} : refusé par l'émetteur ({error:?})", entry.path);
                        match refusal_reason(&error) {
                            Some(reason) => {
                                return Ok(fail(received, counted, index, &entry, reason, detail))
                            }
                            None => bail!(detail),
                        }
                    }
                    other => bail!("{} : message inattendu {other:?}", entry.path),
                }
            }
        }
    }
}

/// Réponse de l'émetteur à la demande du seul hash d'un fichier.
enum Done {
    Hash(Option<Hash>),
    /// Refus qui ne concerne que ce fichier, avec le message d'origine.
    Refused(FailReason, String),
}

async fn expect_done(recv: &mut RecvStream, path: &str) -> Result<Done> {
    match recv_msg(recv, HANDSHAKE_MAX_LEN).await? {
        Message::FileDone { full_hash } => Ok(Done::Hash(full_hash)),
        Message::Error(error) => {
            let detail = format!("{path} : refusé par l'émetteur ({error:?})");
            match refusal_reason(&error) {
                Some(reason) => Ok(Done::Refused(reason, detail)),
                None => bail!(detail),
            }
        }
        other => bail!("{path} : message inattendu {other:?}"),
    }
}

/// Retire de `verified` un fichier relu qui ne correspond pas à la source.
fn unverify(verified: &AtomicU64, bytes: u64) {
    let current = verified.load(Ordering::Relaxed);
    verified.fetch_sub(bytes.min(current), Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Accusé de réception
// ---------------------------------------------------------------------------

/// Construit l'accusé : `final_hash` est le BLAKE3 de la liste des hash écrite
/// par le récepteur ; l'authentifiant couvre aussi la liste des fichiers en
/// échec, pour que l'émetteur puisse s'y fier.
pub fn make_receipt(
    file_count: u32,
    total_bytes: u64,
    final_hash: Hash,
    failed: Vec<FailedFile>,
    session_key: &[u8; 32],
) -> Receipt {
    let mac = receipt_mac(session_key, &final_hash, &failed);
    Receipt {
        file_count,
        total_bytes,
        final_hash,
        failed,
        mac,
    }
}

/// Vérifie qu'un accusé vient bien du destinataire authentifié.
pub fn verify_receipt(receipt: &Receipt, session_key: &[u8; 32]) -> bool {
    let expected = receipt_mac(session_key, &receipt.final_hash, &receipt.failed);
    blake3::Hash::from_bytes(expected) == blake3::Hash::from_bytes(receipt.mac)
}

/// BLAKE3 avec clé de `final_hash`, suivi, pour chaque fichier en échec, de
/// son indice (4 octets gros-boutistes) et du code de la raison (1 octet).
fn receipt_mac(session_key: &[u8; 32], final_hash: &Hash, failed: &[FailedFile]) -> Hash {
    let mut mac = blake3::Hasher::new_keyed(session_key);
    mac.update(final_hash);
    for f in failed {
        mac.update(&f.file.to_be_bytes());
        mac.update(&[f.reason.code()]);
    }
    *mac.finalize().as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lugus_core::protocol::FileEntry;

    fn file(path: &str, kind: FileKind) -> FileEntry {
        FileEntry {
            path: path.to_string(),
            size: 1,
            modified_unix: None,
            kind,
            root_hash: None,
        }
    }

    #[test]
    fn two_places_are_each_read_from_their_own_folder() {
        let base = std::env::temp_dir().join(format!("lugus-sources-{}", std::process::id()));
        let cam = base.join("disque1").join("A001");
        let proxys = base.join("disque2").join("Proxys");
        std::fs::create_dir_all(&cam).unwrap();
        std::fs::create_dir_all(&proxys).unwrap();
        std::fs::write(cam.join("clip.mov"), b"original").unwrap();
        std::fs::write(proxys.join("clip.mp4"), b"proxy").unwrap();

        let source = Source::from_specs(&[
            SourceSpec {
                path: cam.clone(),
                only: None,
            },
            SourceSpec {
                path: proxys.clone(),
                only: None,
            },
        ])
        .unwrap();

        let manifest = source.manifest();
        let paths: Vec<&str> = manifest.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["A001/clip.mov", "Proxys/clip.mp4"]);
        assert_eq!(source.path_of(&manifest.files[0]), cam.join("clip.mov"));
        assert_eq!(source.path_of(&manifest.files[1]), proxys.join("clip.mp4"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn one_source_keeps_its_layout() {
        let base = std::env::temp_dir().join(format!("lugus-une-source-{}", std::process::id()));
        let dir = base.join("J04");
        std::fs::create_dir_all(dir.join("A001")).unwrap();
        std::fs::write(dir.join("A001").join("clip.mov"), b"x").unwrap();

        let source = Source::new(&dir).unwrap();
        assert_eq!(source.manifest().name, "J04");
        assert_eq!(source.manifest().files[0].path, "A001/clip.mov");
        assert_eq!(
            source.path_of(&source.manifest().files[0]),
            dir.join("A001").join("clip.mov")
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn proxies_then_sidecars_then_originals() {
        let manifest = Manifest {
            name: "J04".to_string(),
            files: vec![
                file("A001/clip.mov", FileKind::Original),
                file("A001/clip.xml", FileKind::Sidecar),
                file("Proxy/clip.mov", FileKind::Proxy),
            ],
        };
        let selection = Selection {
            files: vec![0, 1, 2, 99],
            proxies_first: true,
        };
        assert_eq!(order(&manifest, &selection), vec![2, 1, 0]);

        let as_is = Selection {
            files: vec![0, 2],
            proxies_first: false,
        };
        assert_eq!(order(&manifest, &as_is), vec![0, 2]);
    }

    #[test]
    fn busy_file_is_reserved_until_released() {
        let path = std::env::temp_dir().join("lugus-busy-test/A001/clip.mov");
        let first = Busy::try_take(&path).expect("libre au départ");
        assert!(Busy::try_take(&path).is_none(), "déjà réservé");
        let other = Busy::try_take(&path.with_file_name("clip2.mov")).expect("autre fichier libre");
        drop(first);
        assert!(Busy::try_take(&path).is_some(), "libéré");
        drop(other);
    }

    #[test]
    fn counter_never_goes_below_zero() {
        let received = AtomicU64::new(0);
        settle(&received, 0, 10);
        assert_eq!(received.load(Ordering::Relaxed), 0);
        received.store(100, Ordering::Relaxed);
        settle(&received, 40, 30);
        assert_eq!(received.load(Ordering::Relaxed), 110);
    }

    /// Dossier temporaire avec un fichier de `len` octets ; rend la source.
    fn source_with_file(name: &str, len: usize) -> (PathBuf, Vec<u8>, Source) {
        let dir = std::env::temp_dir().join(format!("lugus-read-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let data: Vec<u8> = (0..len).map(|i| (i * 7 % 253) as u8).collect();
        std::fs::write(dir.join("clip.mov"), &data).unwrap();
        let source = Source::new(&dir).unwrap();
        (dir, data, source)
    }

    /// Lit tous les blocs que `read_blocks` envoie, dans un runtime de test.
    fn read_all(
        source: &Source,
        dir: &Path,
        start: u64,
        offset: u64,
        full: blake3::Hasher,
    ) -> (Vec<(u64, usize, Hash)>, std::result::Result<Hash, ReadEnd>) {
        let file = std::fs::File::open(dir.join("clip.mov")).unwrap();
        let size = source.manifest.files[0].size;
        let (tx, mut rx) = tokio::sync::mpsc::channel(READ_AHEAD);
        std::thread::scope(|scope| {
            // `tx` part avec le fil de lecture : fermé à sa fin, comme dans
            // `serve_file`, ce qui termine la réception ci-dessous.
            let reader =
                scope.spawn(move || read_blocks(file, source, 0, start, offset, size, full, &tx));
            let mut got = Vec::new();
            while let Some(block) = rx.blocking_recv() {
                got.push((block.position, block.data.len(), block.hash));
                if got.len() > 100 {
                    break;
                }
            }
            (got, reader.join().unwrap())
        })
    }

    #[test]
    fn source_blocks_are_read_ahead_with_their_hashes() {
        let len = 3 * BLOCK_SIZE as usize + 1000;
        let (dir, data, source) = source_with_file("complet", len);
        let (blocks, full) = read_all(&source, &dir, 0, 0, blake3::Hasher::new());
        assert_eq!(full, Ok(*blake3::hash(&data).as_bytes()));
        assert_eq!(blocks.len(), 4);
        for (position, n, hash) in &blocks {
            let p = *position as usize;
            assert_eq!(*hash, *blake3::hash(&data[p..p + n]).as_bytes());
        }
        assert_eq!(
            blocks[3],
            (
                3 * BLOCK_SIZE,
                1000,
                *blake3::hash(&data[3 * BLOCK_SIZE as usize..]).as_bytes()
            )
        );

        // Reprise au 3e bloc : seuls les blocs à partir de là partent, le hash
        // complet reste celui de tout le fichier.
        let (blocks, full) = read_all(&source, &dir, 0, 2 * BLOCK_SIZE, blake3::Hasher::new());
        assert_eq!(full, Ok(*blake3::hash(&data).as_bytes()));
        assert_eq!(
            blocks.iter().map(|b| b.0).collect::<Vec<_>>(),
            [2 * BLOCK_SIZE, 3 * BLOCK_SIZE]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn source_read_resumes_from_a_remembered_state() {
        let len = 3 * BLOCK_SIZE as usize;
        let (dir, data, source) = source_with_file("reprise", len);
        // État du hash après 2 blocs, comme mémorisé par une lecture passée.
        let mut state = blake3::Hasher::new();
        state.update(&data[..2 * BLOCK_SIZE as usize]);
        let (blocks, full) = read_all(&source, &dir, 2 * BLOCK_SIZE, 2 * BLOCK_SIZE, state);
        assert_eq!(full, Ok(*blake3::hash(&data).as_bytes()));
        assert_eq!(
            blocks.iter().map(|b| b.0).collect::<Vec<_>>(),
            [2 * BLOCK_SIZE]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn source_read_stops_when_nobody_sends() {
        let len = 4 * BLOCK_SIZE as usize;
        let (dir, _, source) = source_with_file("arret", len);
        let file = std::fs::File::open(dir.join("clip.mov")).unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(READ_AHEAD);
        drop(rx); // connexion fermée
        let size = source.manifest.files[0].size;
        let result = read_blocks(file, &source, 0, 0, 0, size, blake3::Hasher::new(), &tx);
        assert_eq!(result, Err(ReadEnd::Stopped));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_from_a_checkpoint_gives_the_same_full_hash() {
        // Intervalle d'un bloc pour le test : un état mémorisé par bloc.
        let data: Vec<u8> = (0..(3 * BLOCK_SIZE + 123) as usize)
            .map(|i| (i * 31 % 251) as u8)
            .collect();
        let expected = *blake3::hash(&data).as_bytes();

        // Première lecture, interrompue après deux blocs.
        let mut memo = HashMemo::new(BLOCK_SIZE);
        let mut full = blake3::Hasher::new();
        for (n, block) in data.chunks(BLOCK_SIZE as usize).take(2).enumerate() {
            full.update(block);
            memo.note((n as u64 + 1) * BLOCK_SIZE, &full);
        }
        assert!(memo.full().is_none());

        // Reprise au 3e bloc : on repart de l'état après deux blocs.
        let (start, mut resumed) = memo.start_for(2 * BLOCK_SIZE);
        assert_eq!(start, 2 * BLOCK_SIZE);
        resumed.update(&data[start as usize..]);
        let hash = *resumed.finalize().as_bytes();
        assert_eq!(hash, expected);

        // Reprise au milieu d'un intervalle : dernier état avant l'offset.
        assert_eq!(memo.start_for(BLOCK_SIZE + BLOCK_SIZE / 2).0, BLOCK_SIZE);
        // Rien de mémorisé avant : on relit depuis le début.
        assert_eq!(memo.start_for(BLOCK_SIZE - 1).0, 0);

        memo.finish(hash);
        assert_eq!(memo.full(), Some(expected));
    }

    #[test]
    fn checkpoints_only_on_the_interval() {
        let mut memo = HashMemo::new(2 * BLOCK_SIZE);
        let state = blake3::Hasher::new();
        memo.note(BLOCK_SIZE, &state);
        assert_eq!(memo.start_for(10 * BLOCK_SIZE).0, 0);
        memo.note(2 * BLOCK_SIZE, &state);
        memo.note(2 * BLOCK_SIZE, &state); // deux fois : un seul état
        memo.note(6 * BLOCK_SIZE, &state);
        memo.note(4 * BLOCK_SIZE, &state); // dans le désordre : rangé
        assert_eq!(memo.checkpoints.len(), 3);
        assert_eq!(memo.start_for(5 * BLOCK_SIZE).0, 4 * BLOCK_SIZE);
        assert_eq!(memo.start_for(100 * BLOCK_SIZE).0, 6 * BLOCK_SIZE);
    }

    #[test]
    fn verified_file_is_recalled_until_it_changes() {
        let dir = std::env::temp_dir().join(format!("lugus-recall-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clip.mov");
        std::fs::write(&path, b"rushes").unwrap();
        let old = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_731_000_000);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();

        assert!(recall(&path).is_none(), "jamais vérifié");
        let local = hash_file(&path, None).unwrap();
        remember(&path, local);
        assert_eq!(recall(&path), Some(local));

        // Même taille, autre date : on relit.
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(old + std::time::Duration::from_secs(60))
            .unwrap();
        drop(file);
        assert!(recall(&path).is_none());

        // Autre taille : on relit aussi.
        remember(&path, local);
        std::fs::write(&path, b"rushes modifies").unwrap();
        assert!(recall(&path).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn receipt_roundtrip() {
        let key = [5u8; 32];
        let receipt = make_receipt(3, 1000, [7u8; 32], Vec::new(), &key);
        assert!(verify_receipt(&receipt, &key));
        assert!(!verify_receipt(&receipt, &[6u8; 32]));

        let mut forged = receipt.clone();
        forged.final_hash = [8u8; 32];
        assert!(!verify_receipt(&forged, &key));
    }

    #[test]
    fn failed_files_are_covered_by_the_receipt() {
        let key = [5u8; 32];
        let failed = vec![FailedFile {
            file: 2,
            reason: FailReason::VerifyFailed,
        }];
        let receipt = make_receipt(2, 900, [7u8; 32], failed, &key);
        assert!(verify_receipt(&receipt, &key));

        // Échec effacé, déplacé ou raison changée en route : refusé.
        let mut hidden = receipt.clone();
        hidden.failed.clear();
        assert!(!verify_receipt(&hidden, &key));
        let mut moved = receipt.clone();
        moved.failed[0].file = 3;
        assert!(!verify_receipt(&moved, &key));
        let mut other = receipt.clone();
        other.failed[0].reason = FailReason::SourceChanged;
        assert!(!verify_receipt(&other, &key));
    }

    #[test]
    fn only_file_level_refusals_let_the_others_continue() {
        assert_eq!(
            refusal_reason(&ProtocolError::SourceChanged),
            Some(FailReason::SourceChanged)
        );
        assert_eq!(
            refusal_reason(&ProtocolError::FileUnavailable),
            Some(FailReason::SourceUnreadable)
        );
        assert_eq!(refusal_reason(&ProtocolError::BadMessage), None);
        assert_eq!(refusal_reason(&ProtocolError::LinkExpired), None);
    }

    #[test]
    fn failed_file_counts_as_handled_not_verified() {
        let entry = FileEntry {
            path: "A001/clip.mov".to_string(),
            size: 100,
            modified_unix: None,
            kind: FileKind::Original,
            root_hash: None,
        };
        // 40 octets déjà reçus pour ce fichier, 500 pour les autres.
        let received = AtomicU64::new(540);
        let outcome = fail(
            &received,
            40,
            7,
            &entry,
            FailReason::SourceChanged,
            "détail".to_string(),
        );
        assert_eq!(received.load(Ordering::Relaxed), 600);
        match outcome {
            Outcome::Failed(f) => {
                assert_eq!((f.index, f.path.as_str()), (7, "A001/clip.mov"));
                assert_eq!(f.reason, FailReason::SourceChanged);
            }
            Outcome::Done(_) => panic!("échec attendu"),
        }

        let verified = AtomicU64::new(150);
        unverify(&verified, 100);
        assert_eq!(verified.load(Ordering::Relaxed), 50);
        unverify(&verified, 100);
        assert_eq!(verified.load(Ordering::Relaxed), 0);
    }
}
