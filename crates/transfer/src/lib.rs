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
//! L'intégrité en route est déjà garantie par QUIC (chiffrement authentifié).
//! Les hash servent à vérifier ce qui est réellement écrit sur le disque et à
//! reprendre un transfert interrompu sans doute possible.
//!
//! Les sessions complètes (poignée de main, événements, anti-veille, mode
//! Noctiluca) sont dans le module `session`.

pub mod power;
pub mod session;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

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
use tokio::io::AsyncReadExt;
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

/// Contenu proposé par l'émetteur : le manifeste et les dossiers où le lire.
pub struct Source {
    parts: Vec<SourcePart>,
    manifest: Manifest,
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
        Ok(Self { parts, manifest })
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
                let (send, recv) = stream.map_err(net_err).context("connexion perdue")?;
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
    let Ok(mut reader) = tokio::fs::File::open(&path).await else {
        return refuse(&mut send, ProtocolError::FileUnavailable).await;
    };
    match reader.metadata().await {
        Ok(metadata) if metadata.len() == entry.size => {}
        _ => return refuse(&mut send, ProtocolError::SourceChanged).await,
    }

    // Le fichier est lu en entier pour calculer son hash complet ; seuls les
    // blocs à partir de `offset` sont envoyés.
    let mut full = blake3::Hasher::new();
    let mut buffer = vec![0u8; BLOCK_SIZE as usize];
    let mut position = 0u64;
    while position < entry.size {
        let len = BLOCK_SIZE.min(entry.size - position) as usize;
        if reader.read_exact(&mut buffer[..len]).await.is_err() {
            return refuse(&mut send, ProtocolError::SourceChanged).await;
        }
        let block = &buffer[..len];
        full.update(block);
        if position >= offset {
            let header = Message::Block {
                offset: position,
                len: len as u32,
                hash: *blake3::hash(block).as_bytes(),
            };
            send_msg(&mut send, &header).await?;
            send.write_all(block).await.map_err(net_err)?;
            sent.fetch_add(len as u64, Ordering::Relaxed);
        }
        position += len as u64;
    }

    let done = Message::FileDone {
        full_hash: Some(*full.finalize().as_bytes()),
    };
    send_msg(&mut send, &done).await?;
    send.finish().map_err(net_err)?;
    Ok(())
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
            let local = spawn_blocking(move || {
                let _busy = busy;
                hash_file(&path, Some(&reread))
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
                    }
                    Message::FileDone { full_hash } => {
                        let reread = verified.clone();
                        let result = spawn_blocking(move || {
                            let _busy = busy;
                            incoming.finish(full_hash, Some(&reread))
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
