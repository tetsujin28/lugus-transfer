//! Test complet en local : un vrai expéditeur et un vrai destinataire
//! (`run_sender`, `run_receiver`), avec lien et code, sur 127.0.0.1 sans DHT
//! ni relais (`Network::local()`).
//!
//! Le destinataire est coupé en plein transfert, puis relancé avec le même
//! lien et le même code. On vérifie : reprise au point atteint (pas depuis
//! zéro), fichiers identiques à la source, MHL complet, accusé de réception
//! chez l'expéditeur, aucun fichier temporaire restant, et le temps mis à
//! retrouver l'expéditeur :
//! - arrêt (bouton Arrêter) : la connexion est fermée proprement, reprise
//!   immédiate ;
//! - plantage (rien n'est fermé) : l'expéditeur constate la perte au bout du
//!   délai d'inactivité de QUIC (10 s), et accepte alors la reprise.
//!
//! Fichier de test à part : il tourne dans son propre processus, la limite
//! de débit qu'il règle (pour avoir le temps de couper) ne gêne aucun autre
//! test.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lugus_noctiluca::Network;
use lugus_transfer::session::{
    run_receiver, run_sender, Emit, Event, ReceiveOptions, SendOptions, SenderCommand,
};
use lugus_transfer::throttle::{mbits_to_bytes, THROTTLE};
use lugus_transfer::SourceSpec;
use tokio::sync::{mpsc, oneshot};

const MIB: usize = 1024 * 1024;

/// Dossier temporaire propre à ce test.
fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lugus-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Contenu reproductible et différent pour chaque fichier.
fn content(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i as u32).wrapping_mul(2_654_435_761) >> 24) as u8 ^ seed)
        .collect()
}

/// Tous les fichiers sous `dir`, chemins relatifs.
fn files_under(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(base, &path, out);
            } else {
                let rel = path.strip_prefix(base).unwrap();
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// Fonction d'événements qui garde tout dans `log` et appelle `then`.
fn recorder(log: Arc<Mutex<Vec<Event>>>, then: impl Fn(&Event) + Send + Sync + 'static) -> Emit {
    Arc::new(move |event: Event| {
        then(&event);
        log.lock().unwrap().push(event);
    })
}

/// Comment le premier essai s'arrête.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Cut {
    /// Comme le bouton Arrêter : la tâche est annulée, la connexion fermée.
    Stop,
    /// Comme un plantage : tout disparaît sans rien fermer ni prévenir.
    Crash,
}

// Les deux cas l'un après l'autre : ils partagent la limite de débit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cut_then_resume_delivers_every_file_verified() {
    for (cut, max_search) in [(Cut::Stop, 3.0), (Cut::Crash, 15.0)] {
        tokio::time::timeout(Duration::from_secs(180), scenario(cut, max_search))
            .await
            .unwrap_or_else(|_| panic!("{cut:?} : le scénario a dépassé 3 minutes"));
    }
}

/// Premier essai, arrêté vers 30 % selon `cut`. Rend les octets reçus au
/// moment de la coupure.
async fn first_attempt(options: ReceiveOptions, cut: Cut) -> u64 {
    let (cut_tx, cut_rx) = std::sync::mpsc::channel::<u64>();
    let cut_tx = Mutex::new(Some(cut_tx));
    let emit = recorder(Arc::new(Mutex::new(Vec::new())), move |event| {
        if let Event::Progress { done, total, .. } = event {
            if *done * 10 >= *total * 3 {
                if let Some(tx) = cut_tx.lock().unwrap().take() {
                    let _ = tx.send(*done);
                }
            }
        }
    });
    match cut {
        Cut::Stop => {
            let receiver = tokio::spawn(run_receiver(options, emit, None));
            let done = tokio::task::spawn_blocking(move || cut_rx.recv().unwrap())
                .await
                .unwrap();
            assert!(!receiver.is_finished(), "le premier essai a fini trop tôt");
            receiver.abort();
            let _ = receiver.await;
            done
        }
        Cut::Crash => {
            // Un moteur d'exécution à lui, coupé net : aucune tâche ne peut
            // plus rien envoyer, pas même la fermeture de la connexion.
            tokio::task::spawn_blocking(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .unwrap();
                let receiver = runtime.spawn(run_receiver(options, emit, None));
                let done = cut_rx.recv().unwrap();
                assert!(!receiver.is_finished(), "le premier essai a fini trop tôt");
                runtime.shutdown_background();
                done
            })
            .await
            .unwrap()
        }
    }
}

async fn scenario(cut: Cut, max_search: f32) {
    // Source : deux originaux et une annexe ARRI de quelques Ko.
    let source = temp(&format!("source-{cut:?}"));
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("A001/A001C001.mov", content(24 * MIB, 1)),
        ("A001/A001C002.mov", content(12 * MIB + 777, 2)),
        ("A001/A001.ale", content(3_500, 3)),
    ];
    for (path, data) in &files {
        let path = source.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }
    let total: u64 = files.iter().map(|(_, d)| d.len() as u64).sum();
    let dest = temp(&format!("dest-{cut:?}"));

    // 160 Mbit/s (20 Mo/s) : environ 2 secondes de transfert, le temps de
    // couper au milieu.
    THROTTLE.set_rate(mbits_to_bytes(160));
    let network = Network::local();

    // --- Expéditeur ----------------------------------------------------------
    let sender_log = Arc::new(Mutex::new(Vec::new()));
    let (ready_tx, ready_rx) = oneshot::channel::<(String, String)>();
    let ready_tx = Mutex::new(Some(ready_tx));
    let sender_emit = recorder(sender_log.clone(), move |event| {
        if let Event::Ready { link, code, .. } = event {
            if let Some(tx) = ready_tx.lock().unwrap().take() {
                let _ = tx.send((link.clone(), code.clone()));
            }
        }
    });
    let (_commands, commands_rx) = mpsc::unbounded_channel::<SenderCommand>();
    let sender = tokio::spawn(run_sender(
        SendOptions {
            sources: vec![SourceSpec {
                path: source.clone(),
                only: None,
            }],
            end_action: Default::default(),
            network: network.clone(),
        },
        sender_emit,
        commands_rx,
    ));
    let (link, code) = ready_rx.await.expect("lien et code de l'expéditeur");

    let options = ReceiveOptions {
        link,
        code,
        dest: dest.clone(),
        parallel: 4,
        start_at: None,
        end_action: Default::default(),
        network: network.clone(),
    };

    // --- Premier essai, coupé vers 30 % ----------------------------------------
    let cut_at = first_attempt(options.clone(), cut).await;
    assert!(cut_at < total, "coupé à {cut_at} sur {total}");

    // --- Reprise, même lien et même code ---------------------------------------
    let second_log = Arc::new(Mutex::new(Vec::new()));
    // Temps jusqu'à la liste des fichiers : l'expéditeur répond vraiment.
    let resumed_at = Arc::new(Mutex::new(None::<f32>));
    let second_emit = {
        let resumed_at = resumed_at.clone();
        let started = std::time::Instant::now();
        recorder(second_log.clone(), move |event| {
            if matches!(event, Event::Manifest { .. }) {
                resumed_at
                    .lock()
                    .unwrap()
                    .get_or_insert(started.elapsed().as_secs_f32());
            }
        })
    };
    run_receiver(options.clone(), second_emit, None)
        .await
        .expect("la reprise doit aboutir");

    // L'expéditeur reçoit l'accusé, puis termine de lui-même.
    let sent = tokio::time::timeout(Duration::from_secs(30), sender)
        .await
        .expect("l'expéditeur doit terminer après l'accusé")
        .unwrap();
    sent.expect("session d'envoi sans erreur");
    THROTTLE.set_rate(0);

    // --- Vérifications ----------------------------------------------------------
    let second = second_log.lock().unwrap().clone();

    // L'expéditeur répond à temps : il n'est pas resté bloqué sur l'ancienne
    // connexion.
    let search = resumed_at
        .lock()
        .unwrap()
        .expect("liste des fichiers reçue pendant la reprise");
    eprintln!("{cut:?} : l'expéditeur a répondu en {search:.1} s");
    assert!(
        search <= max_search,
        "{cut:?} : l'expéditeur a répondu en {search:.1} s (au plus {max_search} s attendues)"
    );

    // Reprise au point atteint : le premier avancement de la reprise n'est
    // pas zéro.
    let first_progress = second
        .iter()
        .find_map(|e| match e {
            Event::Progress { done, .. } => Some(*done),
            _ => None,
        })
        .expect("avancement pendant la reprise");
    assert!(
        first_progress > 0,
        "la reprise est repartie de zéro (coupure à {cut_at} octets)"
    );

    // Bilan de réception : tout vérifié, aucun échec, un MHL.
    let (folder, mhl) = second
        .iter()
        .find_map(|e| match e {
            Event::Received {
                files,
                bytes,
                folder,
                mhl,
                failed,
                ..
            } => {
                assert_eq!(*files, 3, "fichiers vérifiés");
                assert_eq!(*bytes, total, "octets vérifiés");
                assert!(failed.is_empty(), "échecs : {failed:?}");
                Some((PathBuf::from(folder), PathBuf::from(mhl)))
            }
            _ => None,
        })
        .expect("événement de fin de réception");

    // Fichiers identiques à la source, bit pour bit.
    for (path, data) in &files {
        let received = std::fs::read(folder.join(path)).unwrap();
        assert!(received == *data, "{path} diffère de la source");
    }

    // Plus aucun fichier temporaire ; seuls les fichiers et le MHL restent.
    let left = files_under(&folder);
    assert!(
        left.iter().all(|f| !f.contains(".lugus-")),
        "fichiers temporaires restants : {left:?}"
    );
    assert_eq!(left.len(), files.len() + 1, "contenu reçu : {left:?}");

    // MHL : chaque fichier y figure.
    let mhl_text = std::fs::read_to_string(&mhl).expect("MHL lisible");
    for (path, _) in &files {
        let name = Path::new(path).file_name().unwrap().to_string_lossy();
        assert!(mhl_text.contains(name.as_ref()), "{path} absent du MHL");
    }

    // Côté expéditeur : une interruption, puis l'accusé authentique, complet.
    let sender_events = sender_log.lock().unwrap().clone();
    assert!(
        sender_events
            .iter()
            .any(|e| matches!(e, Event::Interrupted { .. })),
        "l'expéditeur aurait dû voir la coupure"
    );
    let delivered = sender_events.iter().find_map(|e| match e {
        Event::Delivered {
            files,
            bytes,
            failed,
            ..
        } => Some((*files, *bytes, failed.len())),
        _ => None,
    });
    assert_eq!(delivered, Some((3, total, 0)), "accusé de réception");

    let _ = std::fs::remove_dir_all(&source);
    let _ = std::fs::remove_dir_all(&dest);
}
