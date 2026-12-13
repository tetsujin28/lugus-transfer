//! Lugus Transfer en ligne de commande : `lugus send`, `lugus receive`, `lugus code`.
//!
//! Toute la logique est dans `lugus_transfer::session` ; ce binaire ne fait
//! qu'afficher les événements, comme l'application le fait dans sa fenêtre.

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use lugus_core::code::{self, AccessCode};
use lugus_core::protocol::FailReason;
use lugus_transfer::power::EndAction;
use lugus_transfer::session::{
    run_receiver, run_sender, Emit, Event, FailedEntry, ReceiveOptions, SendOptions, SenderCommand,
};
use lugus_transfer::throttle::{mbits_to_bytes, THROTTLE};
use lugus_transfer::{SourceSpec, DEFAULT_PARALLEL_FILES};
use tokio::sync::mpsc;

#[derive(Parser)]
#[command(
    name = "lugus",
    version,
    about = "Lugus Transfer : transfert pair à pair de très gros fichiers"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Envoie un fichier ou un dossier : affiche un lien et un code à partager.
    Send {
        /// Fichiers ou dossiers à envoyer (plusieurs endroits possibles : chacun
        /// arrive dans son propre sous-dossier)
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Après la livraison : rien, veille ou extinction
        #[arg(long, default_value = "rien")]
        apres: EndAction,
        /// Limite de débit en Mbit/s (0 : aucune)
        #[arg(long, default_value_t = 0)]
        limit: u64,
    },
    /// Reçoit à partir d'un lien et d'un code.
    Receive {
        /// Lien reçu, de la forme lugus://r/<clé>
        link: String,
        /// Code reçu, de la forme 4821-mot-7 (demandé si absent)
        #[arg(long)]
        code: Option<String>,
        /// Dossier de destination
        #[arg(long, default_value = ".")]
        dest: PathBuf,
        /// Nombre de fichiers reçus en parallèle
        #[arg(long, default_value_t = DEFAULT_PARALLEL_FILES)]
        parallel: usize,
        /// Mode Noctiluca : heure de départ, au format HH:MM
        #[arg(long)]
        depart: Option<String>,
        /// Après la réception : rien, veille ou extinction
        #[arg(long, default_value = "rien")]
        apres: EndAction,
        /// Limite de débit en Mbit/s (0 : aucune)
        #[arg(long, default_value_t = 0)]
        limit: u64,
    },
    /// Génère un code d'exemple, ou vérifie un code donné (sans réseau).
    Code {
        /// Code à vérifier, par exemple 4821-lanterne-7
        check: Option<String>,
    },
}

/// Applique la limite de débit demandée (en Mbit/s, 0 : aucune).
fn set_limit(mbits: u64) {
    THROTTLE.set_rate(mbits_to_bytes(mbits));
    if mbits > 0 {
        eprintln!("Débit limité à {mbits} Mbit/s.");
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Send {
            paths,
            apres,
            limit,
        } => {
            set_limit(limit);
            warn_if_wordlist_is_small();
            let (commands, receiver) = mpsc::unbounded_channel();
            let emit = printer(Some(commands));
            run_sender(
                SendOptions {
                    sources: paths
                        .into_iter()
                        .map(|path| SourceSpec { path, only: None })
                        .collect(),
                    end_action: apres,
                    network: Default::default(),
                },
                emit,
                receiver,
            )
            .await
        }
        Command::Receive {
            link,
            code,
            dest,
            parallel,
            depart,
            apres,
            limit,
        } => {
            set_limit(limit);
            let code = match code {
                Some(code) => code,
                None => prompt("Code : ")?,
            };
            run_receiver(
                ReceiveOptions {
                    link,
                    code,
                    dest,
                    parallel,
                    start_at: depart,
                    end_action: apres,
                    network: Default::default(),
                },
                printer(None),
                None,
            )
            .await
        }
        Command::Code { check } => cmd_code(check),
    }
}

/// Raison d'un échec, en clair.
fn reason_label(reason: FailReason) -> &'static str {
    match reason {
        FailReason::SourceChanged => "modifié chez l'expéditeur depuis la création du lien",
        FailReason::SourceUnreadable => "illisible chez l'expéditeur",
        FailReason::ExistsDifferent => "un fichier différent du même nom existe déjà à destination",
        FailReason::VerifyFailed => "la relecture du disque ne correspond pas à la source",
    }
}

/// Liste des fichiers en échec, pour le bilan de fin.
fn print_failed(failed: &[FailedEntry]) {
    for f in failed {
        eprintln!(
            "  ✕ {} ({}) : {}",
            f.path,
            human(f.size),
            reason_label(f.reason)
        );
    }
}

/// Affiche les événements d'une session. `commands` permet de répondre à un
/// blocage du code côté émetteur.
fn printer(commands: Option<mpsc::UnboundedSender<SenderCommand>>) -> Emit {
    let first_progress: Mutex<Option<(Instant, u64)>> = Mutex::new(None);
    Arc::new(move |event: Event| {
        match event {
        Event::Ready {
            link,
            code,
            name,
            files,
            bytes,
            relay,
        } => {
            println!();
            println!("Lien : {link}");
            println!("Code : {code}");
            println!("Validité : 24 h, 3 essais");
            println!("Contenu « {name} » : {files} fichier(s), {}", human(bytes));
            if !relay {
                eprintln!("Attention : aucun relais joignable, connexions directes seulement.");
            }
            eprintln!("Publication du lien dans la DHT…");
            eprintln!("En attente du destinataire, Ctrl+C pour arrêter.");
        }
        Event::Preparing => eprintln!("Analyse des fichiers à envoyer…"),
        Event::Published { seconds } => eprintln!(
            "Lien en ligne : retrouvé dans la DHT en {seconds:.0} s, le destinataire peut l'utiliser."
        ),
        Event::PublishSlow => eprintln!(
            "Le lien n'est pas encore visible dans la DHT. Il peut fonctionner quand même, laisse Lugus ouvert."
        ),
        Event::NewCode { code } => println!("Nouveau code : {code}"),
        Event::Incoming { path } => eprintln!("Connexion entrante ({})", path_label(&path)),
        Event::WrongCode { remaining } => {
            eprintln!("Code incorrect reçu, {remaining} essai(s) restant(s).")
        }
        Event::Locked => {
            eprintln!("3 essais ratés : le code est bloqué, le lien reste valable.");
            if let Some(commands) = commands.clone() {
                tokio::spawn(async move {
                    match ask_yes_no("Générer un nouveau code ?").await {
                        Ok(true) => {
                            let _ = commands.send(SenderCommand::NewCode);
                        }
                        _ => {
                            eprintln!("Envoi annulé.");
                            std::process::exit(1);
                        }
                    }
                });
            }
        }
        Event::Authenticated { path } => eprintln!("Code accepté ({}).", path_label(&path)),
        Event::Selected { files, bytes } => {
            eprintln!(
                "Le destinataire a choisi {files} fichier(s), {}.",
                human(bytes)
            )
        }
        Event::Interrupted { message, .. } => {
            eprintln!();
            eprintln!("Transfert interrompu : {message}");
            eprintln!("En attente d'une reprise par le destinataire…");
        }
        Event::Delivered {
            files,
            bytes,
            receipt,
            path,
            failed,
        } => {
            eprintln!();
            if failed.is_empty() {
                eprintln!(
                    "Livré et vérifié : {files} fichier(s), {} ({}). Accusé de réception authentique.",
                    human(bytes),
                    path_label(&path)
                );
            } else {
                eprintln!(
                    "Livraison incomplète : {files} fichier(s) livré(s) et vérifié(s), {} ({}), {} en échec. Accusé de réception authentique.",
                    human(bytes),
                    path_label(&path),
                    failed.len()
                );
                print_failed(&failed);
            }
            eprintln!("Empreinte de l'accusé : {receipt}");
        }
        Event::Expired => eprintln!("Le lien a expiré."),
        Event::Waiting { until, seconds } => eprintln!(
            "Mode Noctiluca : départ à {until} (dans {} min).",
            seconds.div_ceil(60)
        ),
        Event::Searching => eprintln!("Recherche de l'émetteur dans la DHT…"),
        Event::SearchRetry { attempt } => {
            eprintln!("Émetteur pas encore trouvé, nouvel essai ({attempt})…")
        }
        Event::Found { seconds, path } => {
            eprintln!("Émetteur trouvé en {seconds:.1} s ({}).", path_label(&path))
        }
        Event::Manifest {
            name,
            files,
            bytes,
            originals,
            proxies,
            sidecars,
        } => {
            println!("Code accepté.");
            println!("Contenu « {name} » : {files} fichier(s), {}", human(bytes));
            println!(
                "  {originals} original(aux), {proxies} proxy(s), {sidecars} fichier(s) annexe(s)"
            );
        }
        // La ligne de commande reçoit tout : pas d'écran de choix.
        Event::Choose { .. } => {}
        Event::Chosen { files, bytes } => {
            eprintln!("{files} fichier(s) choisi(s), {}", human(bytes))
        }
        Event::FileVerified { .. } => {}
        Event::FileFailed { path, reason, .. } => {
            eprintln!();
            eprintln!("Échec : {path} ({}), les autres fichiers continuent.", reason_label(reason));
        }
        Event::Received {
            files,
            bytes,
            seconds,
            mhl,
            path,
            failed,
            ..
        } => {
            eprintln!();
            if failed.is_empty() {
                eprintln!(
                    "Reçu et vérifié : {files} fichier(s), {} en {seconds:.0} s ({}).",
                    human(bytes),
                    path_label(&path)
                );
            } else {
                eprintln!(
                    "Réception incomplète : {files} fichier(s) reçu(s) et vérifié(s), {} en {seconds:.0} s ({}), {} en échec.",
                    human(bytes),
                    path_label(&path),
                    failed.len()
                );
                print_failed(&failed);
            }
            if mhl.is_empty() {
                eprintln!("Aucun fichier vérifié : pas de MHL.");
            } else {
                eprintln!("MHL : {mhl}");
            }
        }
        Event::Finalizing { step } => {
            eprintln!();
            match step.as_str() {
                "mhl" => eprintln!("Réception terminée. Écriture du MHL…"),
                _ => eprintln!("Envoi de l'accusé de réception à l'expéditeur…"),
            }
        }
        Event::Progress {
            done,
            verified,
            total,
            path,
        } => {
            let mut first = first_progress.lock().expect("verrou empoisonné");
            let (since, base) = *first.get_or_insert((Instant::now(), done));
            let elapsed = since.elapsed().as_secs_f64().max(0.001);
            let rate = done.saturating_sub(base) as f64 / elapsed;
            let percent = if total == 0 {
                100.0
            } else {
                done as f64 * 100.0 / total as f64
            };
            let checked = if total == 0 {
                100.0
            } else {
                verified as f64 * 100.0 / total as f64
            };
            eprint!(
                "\r{} / {} ({percent:.0} %), {}/s, vérifié {checked:.0} %, {}     ",
                human(done),
                human(total),
                human(rate as u64),
                path_label(&path)
            );
            let _ = io::stderr().flush();
        }
        Event::EndAction { action } => eprintln!("Action de fin : {action:?}"),
        Event::Error { message, .. } => eprintln!("Erreur : {message}"),
    }
    })
}

fn path_label(path: &str) -> &'static str {
    match path {
        "local" => "réseau local",
        "direct" => "direct",
        "relay" => "relais",
        _ => "chemin inconnu",
    }
}

fn cmd_code(check: Option<String>) -> Result<()> {
    match check {
        Some(text) => {
            let access: AccessCode = text.parse().context("code invalide")?;
            println!("Code valide : {access}");
        }
        None => {
            warn_if_wordlist_is_small();
            let access = AccessCode::generate().context("génération du code")?;
            println!("{access}");
            println!(
                "{} codes possibles avec la liste actuelle",
                code::combinations()
            );
        }
    }
    Ok(())
}

fn warn_if_wordlist_is_small() {
    let count = code::words().len();
    if count < code::RECOMMENDED_WORDS {
        eprintln!(
            "Attention : liste de mots provisoire ({count} mots sur {} prévus), \
             le code est moins robuste que prévu.",
            code::RECOMMENDED_WORDS
        );
    }
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["o", "Ko", "Mo", "Go", "To"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} o")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn prompt(label: &str) -> Result<String> {
    eprint!("{label}");
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line)
}

async fn ask_yes_no(question: &str) -> Result<bool> {
    let question = question.to_string();
    let answer = tokio::task::spawn_blocking(move || -> io::Result<bool> {
        eprint!("{question} [o/N] ");
        io::stderr().flush()?;
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        let line = line.trim().to_lowercase();
        Ok(line == "o" || line == "oui")
    })
    .await
    .map_err(|e| anyhow!("{e}"))??;
    Ok(answer)
}
