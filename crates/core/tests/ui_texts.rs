//! Textes de l'interface (ui/i18n.js) : mêmes clés et mêmes {variables} en
//! français, anglais et espagnol, aucun tiret cadratin, vouvoiement en français.
//! Même contrôle que dans Bandua et Bandua MHL Companion.

/// Les {clés} d'un texte, triées
fn placeholders(s: &str) -> Vec<String> {
    let mut v = vec![];
    let mut rest = s;
    while let Some(a) = rest.find('{') {
        match rest[a + 1..].find('}') {
            Some(b) => {
                v.push(rest[a + 1..a + 1 + b].to_string());
                rest = &rest[a + 2 + b..];
            }
            None => break,
        }
    }
    v.sort();
    v
}

/// Interface (ui/i18n.js) : les mêmes clés en français, anglais et espagnol,
/// avec les mêmes {clés}, et sans tiret cadratin
#[test]
fn ui_texts_complete() {
    let js = include_str!("../../../ui/i18n.js");
    let langs = ["fr", "en", "es"];
    let tables: Vec<Vec<(String, String)>> = langs.iter().map(|l| ui_table(js, l)).collect();
    assert!(tables[0].len() > 50, "{}", tables[0].len());
    let keys = |t: &Vec<(String, String)>| {
        let mut k: Vec<String> = t.iter().map(|(k, _)| k.clone()).collect();
        k.sort();
        k
    };
    for (i, l) in langs.iter().enumerate() {
        assert_eq!(
            keys(&tables[i]),
            keys(&tables[0]),
            "interface : clés de « {l} » différentes du français"
        );
        for (k, v) in &tables[i] {
            assert!(
                !v.contains('\u{2014}'),
                "interface {k} ({l}) : tiret cadratin"
            );
            let fr = &tables[0].iter().find(|(kk, _)| kk == k).unwrap().1;
            assert_eq!(
                placeholders(v),
                placeholders(fr),
                "interface {k} ({l}) : clés différentes"
            );
        }
    }
}

/// L'interface française vouvoie (l'espagnol tutoie, comme les autres apps de Dom)
#[test]
fn ui_french_uses_vous() {
    let js = include_str!("../../../ui/i18n.js");
    for (k, v) in ui_table(js, "fr") {
        let low = format!(
            " {} ",
            v.to_lowercase()
                .replace(['.', ',', '(', ')', ':', '«', '»'], " ")
        );
        for w in [" tu ", " te ", " ton ", " ta ", " tes ", " toi ", " t'"] {
            assert!(
                !low.contains(w),
                "interface {k} : tutoiement ({w:?}) dans « {v} »"
            );
        }
    }
}

/// Lit la table d'une langue de ui/i18n.js : (clé, texte brut de la valeur)
fn ui_table(js: &str, lang: &str) -> Vec<(String, String)> {
    let start = js
        .find(&format!("\n  {lang}: {{"))
        .unwrap_or_else(|| panic!("langue {lang} absente"))
        + lang.len()
        + 6;
    let b = js.as_bytes();
    let mut out = vec![];
    let mut i = start;
    let mut depth = 1; // dans l'objet de la langue
    let mut ident = String::new();
    let mut key: Option<String> = None;
    let mut value = String::new();
    while i < b.len() && depth > 0 {
        let c = b[i] as char;
        if c == '"' || c == '\'' || c == '`' {
            // chaîne : jusqu'au guillemet fermant, échappements compris
            let q = b[i];
            let mut j = i + 1;
            while j < b.len() && b[j] != q {
                j += if b[j] == b'\\' { 2 } else { 1 };
            }
            if key.is_some() {
                value.push_str(&js[i + 1..j]);
            }
            i = j + 1;
            continue;
        }
        match c {
            '{' | '[' | '(' => depth += 1,
            '}' | ']' | ')' => depth -= 1,
            ',' if depth == 1 => {
                if let Some(k) = key.take() {
                    out.push((k, std::mem::take(&mut value)));
                }
            }
            ':' if depth == 1 && key.is_none() && !ident.is_empty() => {
                key = Some(std::mem::take(&mut ident))
            }
            c if depth == 1 && key.is_none() && (c.is_alphanumeric() || c == '_') => ident.push(c),
            c if depth == 1 && key.is_none() && !c.is_whitespace() => ident.clear(),
            _ => {}
        }
        if c.is_whitespace() && key.is_none() && depth == 1 && !ident.is_empty() {
            // un identifiant ne contient pas d'espace : on attend le « : »
        }
        i += c.len_utf8();
    }
    if let Some(k) = key.take() {
        out.push((k, value));
    }
    out
}
