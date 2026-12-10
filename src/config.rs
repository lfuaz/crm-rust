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

pub const HELP: &str = concat!("crm-rust ", env!("CARGO_PKG_VERSION"), r#" : CRM collaboratif façon tableur (serveur web + front intégré)

UTILISATION
  crm-rust [--config <fichier>]                         démarre le serveur
  crm-rust [--config <fichier>] create-user <email> <nom> <mot de passe>
                                                        crée un compte sans passer par la page web
  crm-rust --help                                       cette aide

Sans réglage, le serveur écoute sur http://0.0.0.0:3100 et range ses données dans crm.db
(SQLite) dans le dossier courant. Le premier compte se crée librement sur la page de connexion.

FICHIER DE CONFIGURATION (facultatif)
  Lu depuis --config <fichier>, sinon depuis crm.conf dans le dossier courant s'il existe.
  Une ligne CLÉ=valeur par réglage ; les lignes vides et celles qui commencent par # sont ignorées ;
  les guillemets autour de la valeur sont facultatifs. Une clé inconnue arrête le démarrage.
  Une variable d'environnement de même nom l'emporte sur le fichier.

  DATABASE_URL    base de données              défaut : sqlite://crm.db?mode=rwc
                  MySQL : mysql://utilisateur:motdepasse@hôte:3306/base (tables créées au démarrage)
  BIND            adresse et port d'écoute     défaut : 0.0.0.0:3100 (127.0.0.1:3100 = cette machine seulement)
  ALLOW_SIGNUP    1 = inscription ouverte à tous ; sinon seul le premier compte est libre
  COOKIE_SECURE   1 derrière HTTPS (cookie de session marqué Secure)
  LOCK_TTL_SECS   secondes avant qu'un verrou de cellule inactif tombe   défaut : 120

EXEMPLE (crm.conf)
  # base MySQL, accessible seulement depuis cette machine
  DATABASE_URL=mysql://crm:motdepasse@127.0.0.1:3306/crm
  BIND=127.0.0.1:3100

Agents IA : créer un jeton dans le menu profil → API & MCP, serveur MCP sur /mcp.
"#);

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
    eprintln!("configuration : {msg}\n(détail des réglages : crm-rust --help)");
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
