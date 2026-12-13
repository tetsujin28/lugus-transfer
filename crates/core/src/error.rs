//! Erreurs codées : un code stable que l'interface traduit, des paramètres,
//! et le message français d'origine (ligne de commande, journal).
//!
//! Une erreur `Coded` se glisse dans une chaîne `anyhow` (comme erreur ou comme
//! contexte) ou dans une `std::io::Error` ; `find` la retrouve. Les erreurs
//! sans code (bibliothèques réseau notamment) gardent seulement leur message.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;

use serde::Serialize;

/// Codes stables, envoyés à l'interface en `snake_case`. L'interface affiche la
/// chaîne `err_<code>` de `ui/i18n.js`. Ne jamais renommer un code existant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// L'émetteur n'a pas pu être joint.
    NotFound,
    /// Code incorrect, plus aucun essai.
    CodeNoneLeft,
    /// Code incorrect ; paramètre `n` : essais restants.
    CodeLeft,
    /// Essai trop rapproché ; paramètre `s` : secondes à attendre.
    TooSoon,
    /// Code bloqué chez l'émetteur.
    Locked,
    /// Version du protocole ou du lien incompatible.
    Version,
    /// Lien expiré.
    Expired,
    /// L'émetteur sert déjà un autre destinataire.
    Busy,
    /// Message mal formé refusé par l'émetteur.
    BadMessage,
    /// Un fichier a changé chez l'émetteur ; paramètre `path` éventuel.
    SourceChanged,
    /// Un fichier est illisible chez l'émetteur ; paramètre `path` éventuel.
    FileUnavailable,
    /// Un fichier différent du même nom existe à destination ; paramètre `path`.
    Exists,
    /// Les données relues ne correspondent pas à la source ; paramètre `path`.
    Hash,
    /// Place insuffisante ; paramètres `need` et `free`, en octets.
    NoSpace,
    /// Code mal formé (vérifié en local).
    CodeInvalid,
    /// Lien mal formé.
    LinkInvalid,
    /// L'émetteur n'a pas prouvé qu'il connaît le code.
    SenderProof,
    /// La machine jointe n'est pas celle du lien.
    WrongMachine,
    /// Rien à envoyer dans la source choisie.
    NothingToSend,
    /// Des fichiers choisis ont disparu ou changé de nom.
    FilesGone,
    /// Aucun fichier choisi.
    NothingChosen,
    /// Connexion perdue en cours de transfert.
    ConnectionLost,
}

/// Erreur avec un code stable, ses paramètres et le message français.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coded {
    pub code: ErrorCode,
    pub params: BTreeMap<String, String>,
    message: String,
}

impl Coded {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            params: BTreeMap::new(),
            message: message.into(),
        }
    }

    /// Ajoute un paramètre, repris dans le texte traduit par l'interface.
    pub fn with(mut self, name: &str, value: impl ToString) -> Self {
        self.params.insert(name.to_string(), value.to_string());
        self
    }

    /// Le message français d'origine.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// La même erreur, rangée dans une `std::io::Error` du genre `kind`.
    pub fn into_io(self, kind: std::io::ErrorKind) -> std::io::Error {
        std::io::Error::new(kind, self)
    }
}

impl fmt::Display for Coded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for Coded {}

/// L'erreur codée portée par `error` lui-même, ou rangée dans une
/// `std::io::Error`.
pub fn as_coded<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a Coded> {
    if let Some(coded) = error.downcast_ref::<Coded>() {
        return Some(coded);
    }
    error
        .downcast_ref::<std::io::Error>()
        .and_then(|io| io.get_ref())
        .and_then(|inner| inner.downcast_ref::<Coded>())
}

/// Première erreur codée en descendant la chaîne des causes de `error`.
pub fn find<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a Coded> {
    let mut current = Some(error);
    while let Some(error) = current {
        if let Some(coded) = as_coded(error) {
            return Some(coded);
        }
        current = error.source();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Outer(std::io::Error);
    impl fmt::Display for Outer {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "écriture : {}", self.0)
        }
    }
    impl Error for Outer {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn coded_keeps_its_french_message() {
        let coded =
            Coded::new(ErrorCode::CodeLeft, "code incorrect, 2 essai(s) restant(s)").with("n", 2);
        assert_eq!(coded.to_string(), "code incorrect, 2 essai(s) restant(s)");
        assert_eq!(coded.params.get("n").map(String::as_str), Some("2"));
    }

    #[test]
    fn found_inside_io_error_and_through_sources() {
        let coded = Coded::new(ErrorCode::Hash, "bloc altéré à 0").with("path", "A001/clip.mov");
        let io = coded.clone().into_io(std::io::ErrorKind::InvalidData);
        assert_eq!(io.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(io.to_string(), "bloc altéré à 0");
        let outer = Outer(io);
        assert_eq!(find(&outer), Some(&coded));

        let plain = Outer(std::io::Error::other("rien de codé"));
        assert_eq!(find(&plain), None);
    }

    #[test]
    fn codes_are_snake_case() {
        let names: Vec<String> = [
            ErrorCode::NoSpace,
            ErrorCode::CodeNoneLeft,
            ErrorCode::NotFound,
        ]
        .iter()
        .map(|c| serde_json::to_string(c).unwrap())
        .collect();
        assert_eq!(
            names,
            ["\"no_space\"", "\"code_none_left\"", "\"not_found\""]
        );
    }
}
