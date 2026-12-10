//! Fichier de configuration optionnel, au format `CLÉ=valeur` (mêmes clés que les variables d'environnement) :
//!
//! ```text
//! # crm.conf
//! DATABASE_URL=mysql://crm:motdepasse@127.0.0.1:3306/crm
//! BIND=127.0.0.1:3100
//! ```
//!
//! Cherché dans `--config <fichier>`, sinon `./crm.conf`. Sans fichier : SQLite `crm.db` dans le dossier courant.
//! Une variable d'environnement déjà définie l'emporte sur le fichier.

/// Clés reconnues : une faute de frappe dans le fichier est signalée au lieu d'être ignorée en silence.
const KEYS: &[&str] = &["DATABASE_URL", "BIND", "ALLOW_SIGNUP", "COOKIE_SECURE", "LOCK_TTL_SECS"];

fn parse(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (k, v) = line.split_once('=').ok_or_else(|| format!("ligne {} : « CLÉ=valeur » attendu", n + 1))?;
        let k = k.trim();
        if !KEYS.contains(&k) {
            return Err(format!("ligne {} : clé inconnue « {k} » (connues : {})", n + 1, KEYS.join(", ")));
        }
        let v = v.trim();
        let v = v.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(v);
        out.push((k.to_string(), v.to_string()));
    }
    Ok(out)
}

/// Retire `--config <fichier>` des arguments et charge le fichier dans l'environnement du processus.
/// À appeler avant de démarrer le runtime (aucun autre thread ne lit l'environnement à ce moment).
pub fn load(args: &mut Vec<String>) {
    let explicit = args.iter().position(|a| a == "--config").map(|i| {
        let Some(path) = args.get(i + 1).cloned() else { fail("--config : chemin du fichier manquant") };
        args.drain(i..=i + 1);
        path
    });
    let path = explicit.clone().unwrap_or_else(|| "crm.conf".into());
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) if explicit.is_none() => return, // pas de crm.conf : valeurs par défaut (SQLite)
        Err(e) => fail(&format!("{path} : {e}")),
    };
    let pairs = parse(&text).unwrap_or_else(|e| fail(&format!("{path} : {e}")));
    for (k, v) in pairs {
        if std::env::var_os(&k).is_none() {
            std::env::set_var(k, v);
        }
    }
    println!("configuration : {path}");
}

fn fail(msg: &str) -> ! {
    eprintln!("configuration : {msg}");
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_conf() {
        let p = parse("# commentaire\n\nDATABASE_URL = \"mysql://u:p@h/db\"\nBIND=127.0.0.1:3100\n").unwrap();
        assert_eq!(p, vec![("DATABASE_URL".into(), "mysql://u:p@h/db".into()), ("BIND".into(), "127.0.0.1:3100".into())]);
        assert!(parse("DATABSE_URL=x").unwrap_err().contains("clé inconnue"));
        assert!(parse("pas de signe égal").is_err());
    }
}
