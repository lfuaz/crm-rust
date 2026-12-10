mod auth;
mod config;
mod mcp;
mod ops;
mod presence;
mod web;

use std::sync::{Arc, RwLock};

use axum::{
    extract::{FromRef, Path, State},
    http::StatusCode,
    routing::{get, patch, post, put},
    Extension, Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sqlx::{any::AnyPoolOptions, AnyConnection, AnyPool, Row};

/// Colonnes de départ, créées avec la table puis inscrites dans `_columns`.
const BASE_COLUMNS: &[&str] = &["nom", "prenom", "email", "telephone", "entreprise", "statut"];
/// Types proposés dans la modale. booléen stocké 0/1 et date en ISO texte : même rendu SQLite et MySQL.
const TYPES: &[(&str, &str)] = &[
    ("text", "VARCHAR(255)"),
    ("integer", "BIGINT"),
    ("decimal", "DOUBLE"),
    ("boolean", "BIGINT"),
    ("date", "VARCHAR(10)"),
    ("enum", "VARCHAR(255)"),
];

/// Colonnes automatiques (hors `_columns`, non modifiables) : horodatage local à la seconde.
const SYS_COLUMNS: &[&str] = &["created_at", "updated_at"];

/// Verrou de schéma : ajout/renommage/suppression/réordre de colonnes et règles en écriture (un à la fois),
/// création/édition de lignes en lecture : une écriture de cellule ne tombe jamais sur une colonne à moitié renommée.
static SCHEMA: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());
const MAX_COLUMNS: usize = 200;
/// Noms interdits : id, alias internes SQLite, colonnes système, préfixe _ (tables internes).
fn reserved(n: &str) -> bool {
    matches!(n, "id" | "rowid" | "oid" | "_rowid_") || n.starts_with('_') || SYS_COLUMNS.contains(&n)
}

fn now_str() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Date relative : `today`, `today+7d`, `today-1m` (d jours, w semaines, m mois, y années).
fn resolve_date(expr: &str) -> Option<String> {
    use chrono::{Days, Months};
    let e: String = expr.to_lowercase().chars().filter(|c| !c.is_whitespace()).collect();
    let rest = e.strip_prefix("today")?;
    let mut d = chrono::Local::now().date_naive();
    if !rest.is_empty() {
        let sign = rest.chars().next()?;
        let body = &rest[sign.len_utf8()..];
        let unit = body.chars().last()?;
        let n: u32 = body.strip_suffix(unit)?.parse().ok().filter(|n| *n <= 10_000)?;
        let neg = match sign { '+' => false, '-' => true, _ => return None };
        d = match (unit, neg) {
            ('d', false) => d.checked_add_days(Days::new(n.into()))?,
            ('d', true) => d.checked_sub_days(Days::new(n.into()))?,
            ('w', false) => d.checked_add_days(Days::new(u64::from(n) * 7))?,
            ('w', true) => d.checked_sub_days(Days::new(u64::from(n) * 7))?,
            ('m', false) => d.checked_add_months(Months::new(n))?,
            ('m', true) => d.checked_sub_months(Months::new(n))?,
            ('y', false) => d.checked_add_months(Months::new(n.checked_mul(12)?))?,
            ('y', true) => d.checked_sub_months(Months::new(n.checked_mul(12)?))?,
            _ => return None,
        };
    }
    use chrono::Datelike;
    (1..=9999).contains(&d.year()).then(|| d.format("%Y-%m-%d").to_string()) // sinon "+12026-…", refusé ailleurs
}

/// Défaut à stocker : l'expression relative telle quelle (recalculée à chaque création), sinon la valeur typée.
fn default_text(kind: &str, raw: &Value, typed: &Typed) -> Option<String> {
    match raw.as_str() {
        Some(s) if kind == "date" && resolve_date(s).is_some() => Some(s.to_lowercase().chars().filter(|c| !c.is_whitespace()).collect()),
        _ => typed.as_default(),
    }
}

type ApiResult<T> = Result<T, (StatusCode, String)>;

/// Erreur interne : détail dans le log du serveur, message générique au client (pas de fuite SQL).
fn err(e: impl std::fmt::Display) -> (StatusCode, String) {
    eprintln!("erreur interne : {e}");
    (StatusCode::INTERNAL_SERVER_ERROR, "erreur interne".into())
}
fn bad(msg: impl Into<String>) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, msg.into())
}

/// Colonnes gardées en mémoire : évite de relire _columns à chaque frappe. Rechargées après chaque changement de schéma.
type Cache = Arc<RwLock<Vec<Col>>>;

#[derive(Clone, FromRef)]
struct AppState {
    pool: AnyPool,
    cols: Cache,
    mysql: bool,
    hub: Arc<presence::Hub>,
}

async fn refresh(pool: &AnyPool, cache: &Cache) -> Result<(), (StatusCode, String)> {
    let mut conn = pool.acquire().await.map_err(err)?;
    let fresh = columns(&mut conn).await.map_err(err)?;
    *cache.write().unwrap() = fresh;
    Ok(())
}

fn cached(cache: &Cache) -> Vec<Col> {
    cache.read().unwrap().clone()
}

#[derive(Clone)]
struct Col {
    name: String,
    kind: String,
    default: Option<String>,
    /// choix autorisés (type enum), stockés en JSON dans _columns.options
    options: Vec<String>,
    /// lecture seule : refuse les éditions de cellules (défini à la création)
    readonly: bool,
}

/// Liste de choix nettoyée : sans vide ni doublon, 1 à 100 choix de 255 caractères max.
fn clean_options(raw: &[String]) -> Result<Vec<String>, (StatusCode, String)> {
    // borne avant le dédoublonnage quadratique : 100 000 choix bloquaient le verrou de schéma ~1 min
    if raw.len() > 1000 {
        return Err(bad("liste de choix : entre 1 et 100 choix"));
    }
    let mut out: Vec<String> = Vec::new();
    for o in raw.iter().map(|o| o.trim()).filter(|o| !o.is_empty()) {
        if o.chars().count() > 255 {
            return Err(bad("choix : 255 caractères max"));
        }
        if !out.iter().any(|x| x == o) {
            out.push(o.to_string());
        }
    }
    if out.is_empty() || out.len() > 100 {
        return Err(bad("liste de choix : entre 1 et 100 choix"));
    }
    Ok(out)
}

/// Valeur d'une liste de choix : vide ou l'un des choix.
fn check_choice(kind: &str, options: &[String], t: &Typed) -> Result<(), (StatusCode, String)> {
    match t {
        Typed::Text(Some(v)) if kind == "enum" && !v.is_empty() && !options.contains(v) => Err(bad(format!("choix inconnu : {v}"))),
        _ => Ok(()),
    }
}

/// Valeur typée prête à binder (jamais concaténée dans le SQL).
enum Typed {
    Text(Option<String>),
    Int(Option<i64>),
    Float(Option<f64>),
}

impl Typed {
    /// Forme stockée dans _columns.default_value (None = pas de défaut).
    fn as_default(&self) -> Option<String> {
        match self {
            Typed::Text(Some(s)) if !s.is_empty() => Some(s.clone()),
            Typed::Int(Some(n)) => Some(n.to_string()),
            Typed::Float(Some(f)) => Some(f.to_string()),
            _ => None,
        }
    }
    fn json(&self) -> Value {
        match self {
            Typed::Text(v) => json!(v),
            Typed::Int(v) => json!(v),
            Typed::Float(v) => json!(v),
        }
    }
}

/// Convertit une saisie (JSON ou texte collé) vers le type de la colonne. Vide = NULL (texte vide pour le type texte).
fn parse(kind: &str, v: &Value) -> Result<Typed, String> {
    let s = match v {
        Value::Null => String::new(),
        Value::String(s) => s.trim().to_string(),
        Value::Bool(b) => (if *b { "1" } else { "0" }).into(),
        other => other.to_string(),
    };
    if s.is_empty() {
        return Ok(match kind {
            "text" | "enum" => Typed::Text(Some(String::new())),
            "integer" | "boolean" => Typed::Int(None),
            "decimal" => Typed::Float(None),
            _ => Typed::Text(None),
        });
    }
    match kind {
        "text" | "enum" => {
            if s.chars().count() > 255 {
                return Err("255 caractères max".into());
            }
            Ok(Typed::Text(Some(s)))
        }
        "integer" => s.parse().map(|n| Typed::Int(Some(n))).map_err(|_| format!("entier invalide : {s}")),
        "decimal" => s
            .replace(',', ".")
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .map(|f| Typed::Float(Some(f)))
            .ok_or_else(|| format!("nombre invalide : {s}")),
        "boolean" => match s.to_lowercase().as_str() {
            "1" | "true" | "oui" | "vrai" | "x" | "✓" => Ok(Typed::Int(Some(1))),
            "0" | "false" | "non" | "faux" => Ok(Typed::Int(Some(0))),
            _ => Err(format!("booléen invalide : {s}")),
        },
        "date" => {
            if let Some(d) = resolve_date(&s) {
                return Ok(Typed::Text(Some(d)));
            }
            // saisie française JJ/MM/AAAA → ISO
            let s = match s.split('/').collect::<Vec<_>>()[..] {
                [d, m, y] if d.len() <= 2 && m.len() <= 2 && y.len() == 4 => format!("{y}-{m:0>2}-{d:0>2}"),
                _ => s,
            };
            // longueur 10 : pas d'années à 5 chiffres ; chrono vérifie le calendrier (pas de 31 février)
            let ok = s.len() == 10 && chrono::NaiveDate::parse_from_str(&s, "%Y-%m-%d").is_ok();
            if ok { Ok(Typed::Text(Some(s))) } else { Err(format!("date invalide (AAAA-MM-JJ) : {s}")) }
        }
        _ => Err(format!("type inconnu : {kind}")),
    }
}

fn bind<'q>(q: sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments<'q>>, v: Typed) -> sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments<'q>> {
    match v {
        Typed::Text(v) => q.bind(v),
        Typed::Int(v) => q.bind(v),
        Typed::Float(v) => q.bind(v),
    }
}

/// MySQL remplit last_insert_id ; SQLite via Any non, d'où le repli sur la même connexion.
async fn last_id(conn: &mut AnyConnection, res: &sqlx::any::AnyQueryResult) -> Result<i64, sqlx::Error> {
    match res.last_insert_id() {
        Some(id) => Ok(id),
        None => sqlx::query_scalar("SELECT last_insert_rowid()").fetch_one(conn).await,
    }
}

/// Colonne TEXT : le pilote Any la rend en texte sous SQLite, en BLOB (octets UTF-8) sous MySQL.
fn text(r: &sqlx::any::AnyRow, col: &str) -> Option<String> {
    r.try_get::<Option<String>, _>(col)
        .ok()
        .flatten()
        .or_else(|| r.try_get::<Option<Vec<u8>>, _>(col).ok().flatten().and_then(|b| String::from_utf8(b).ok()))
}

async fn columns(conn: &mut AnyConnection) -> Result<Vec<Col>, sqlx::Error> {
    let rows = sqlx::query("SELECT name, kind, default_value, options, readonly FROM _columns ORDER BY position").fetch_all(conn).await?;
    Ok(rows
        .iter()
        .map(|r| Col {
            name: r.get("name"),
            kind: r.get("kind"),
            default: r.get("default_value"),
            options: text(r, "options").and_then(|o| serde_json::from_str(&o).ok()).unwrap_or_default(),
            readonly: r.get::<Option<i64>, _>("readonly").unwrap_or(0) != 0,
        })
        .collect())
}

fn main() {
    let mut args: Vec<String> = std::env::args().collect();
    if args.iter().skip(1).any(|a| matches!(a.as_str(), "--help" | "-h" | "help")) {
        print!("{}", config::HELP);
        return;
    }
    config::load(&mut args); // avant le runtime : l'environnement n'est modifié qu'ici
    tokio::runtime::Runtime::new().expect("runtime tokio").block_on(run(args));
}

async fn run(args: Vec<String>) {
    sqlx::any::install_default_drivers();
    let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite://crm.db?mode=rwc".into());
    let pool = AnyPoolOptions::new().max_connections(5).connect(&url).await.expect("connexion DB");

    // Seule différence de dialecte : la clé auto-incrémentée.
    let mysql = url.starts_with("mysql");
    if !mysql {
        // WAL : lectures pendant les écritures, écritures bien plus rapides (réglage persistant dans le fichier)
        sqlx::query("PRAGMA journal_mode=WAL").execute(&pool).await.expect("WAL");
    }
    let id_col = if mysql { "BIGINT PRIMARY KEY AUTO_INCREMENT" } else { "INTEGER PRIMARY KEY AUTOINCREMENT" };
    let cols: Vec<String> = BASE_COLUMNS.iter().map(|c| format!("{c} VARCHAR(255) NOT NULL DEFAULT ''")).collect();
    // ancienne base : la table s'appelait `contacts` (renommée en `leads` le 2026-12-10)
    if sqlx::query("SELECT 1 FROM contacts LIMIT 0").execute(&pool).await.is_ok() {
        sqlx::query("ALTER TABLE contacts RENAME TO leads").execute(&pool).await.expect("renommage contacts → leads");
    }
    for ddl in [
        format!("CREATE TABLE IF NOT EXISTS leads (id {id_col}, {})", cols.join(", ")),
        "CREATE TABLE IF NOT EXISTS _settings (name VARCHAR(64) PRIMARY KEY, value TEXT NOT NULL)".into(),
        "CREATE TABLE IF NOT EXISTS _columns (name VARCHAR(64) PRIMARY KEY, kind VARCHAR(16) NOT NULL, default_value VARCHAR(255), position BIGINT NOT NULL)".into(),
    ] {
        sqlx::query(&ddl).execute(&pool).await.expect("création tables");
    }
    for ddl in auth::ddl(id_col) {
        sqlx::query(&ddl).execute(&pool).await.expect("création tables auth");
    }
    if sqlx::query("SELECT options FROM _columns LIMIT 0").execute(&pool).await.is_err() {
        sqlx::query("ALTER TABLE _columns ADD COLUMN options TEXT").execute(&pool).await.expect("ajout _columns.options");
    }
    if sqlx::query("SELECT readonly FROM _columns LIMIT 0").execute(&pool).await.is_err() {
        sqlx::query("ALTER TABLE _columns ADD COLUMN readonly BIGINT NOT NULL DEFAULT 0").execute(&pool).await.expect("ajout _columns.readonly");
    }
    for c in SYS_COLUMNS {
        if sqlx::query(&format!("SELECT {c} FROM leads LIMIT 0")).execute(&pool).await.is_err() {
            sqlx::query(&format!("ALTER TABLE leads ADD COLUMN {c} VARCHAR(19)")).execute(&pool).await.expect("ajout horodatage");
            // lignes antérieures : date réelle inconnue, on prend l'instant de la migration
            sqlx::query(&format!("UPDATE leads SET {c} = ? WHERE {c} IS NULL")).bind(now_str()).execute(&pool).await.expect("horodatage");
        }
    }
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _columns").fetch_one(&pool).await.unwrap();
    if n == 0 {
        for (i, c) in BASE_COLUMNS.iter().enumerate() {
            sqlx::query("INSERT INTO _columns (name, kind, default_value, position) VALUES (?, 'text', NULL, ?)")
                .bind(*c)
                .bind(i as i64)
                .execute(&pool)
                .await
                .unwrap();
        }
    }

    if args.get(1).map(String::as_str) == Some("create-user") {
        let [login, name, password] = [2, 3, 4].map(|i| args.get(i).cloned().unwrap_or_default());
        if login.is_empty() || name.is_empty() || password.is_empty() {
            eprintln!("usage : crm-rust create-user <identifiant> <nom> <mot de passe>");
            std::process::exit(2);
        }
        match auth::create_user_cli(&pool, &login, &name, &password).await {
            Ok(()) => println!("compte « {login} » créé"),
            Err(e) => {
                eprintln!("échec : {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    let cache: Cache = Arc::new(RwLock::new(Vec::new()));
    refresh(&pool, &cache).await.expect("lecture _columns");
    let state = AppState { hub: presence::Hub::new(cache.clone()), cols: cache, pool, mysql };
    state.hub.spawn_lock_sweeper();
    // tout est derrière le portail, sauf la page de connexion et les routes d'auth
    let protected = Router::new()
        .route("/api/leads", get(list).post(create))
        .route("/api/leads/batch", patch(update_many))
        .route("/api/leads/{id}", patch(update).delete(remove))
        .route("/api/columns", post(add_column))
        .route("/api/columns/order", put(reorder))
        .route("/api/column/{name}", patch(edit_column).delete(drop_column))
        .route("/api/rules", put(save_rules))
        .route("/ws", get(presence::ws))
        .route("/api/tokens", get(auth::list_tokens).post(auth::create_token))
        .route("/api/tokens/{id}", axum::routing::delete(auth::delete_token))
        .route("/mcp", post(mcp::handle))
        .route("/api/ops", get(ops::list_ops))
        .route("/api/op/{name}", post(ops::rest))
        .fallback(web::asset)
        .layer(axum::middleware::from_fn_with_state(state.clone(), auth::require_auth))
        .with_state(state.clone());
    let app = Router::new()
        .route("/login.html", get(web::asset))
        .route("/api/auth/login", post(auth::login))
        .route("/api/auth/register", post(auth::register))
        .route("/api/auth/logout", post(auth::logout))
        .route("/api/auth/me", get(auth::me))
        .with_state(state)
        .fallback_service(protected)
        .layer(axum::middleware::from_fn(guard))
        .layer(axum::middleware::from_fn(log_request));

    let addr = std::env::var("BIND").unwrap_or_else(|_| "0.0.0.0:3100".into());
    println!("http://{addr}");
    axum::serve(tokio::net::TcpListener::bind(&addr).await.unwrap(), app).await.unwrap();
}

/// Anti-CSRF / anti-détournement de WebSocket : une requête qui écrit (ou /ws) venant d'une autre origine est refusée.
/// Les navigateurs envoient toujours Origin sur ces requêtes ; sans Origin (curl, outils) on laisse passer.
/// Ajoute aussi les en-têtes de sécurité à toutes les réponses.
async fn guard(req: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    use axum::{http::{header, HeaderValue, Method}, response::IntoResponse};
    let writes = !matches!(*req.method(), Method::GET | Method::HEAD) || req.uri().path() == "/ws";
    if writes && !same_origin(req.headers()) {
        return (StatusCode::FORBIDDEN, "origine refusée").into_response();
    }
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("same-origin"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store")); // données privées : ni cache partagé ni retour arrière après déconnexion
    // scripts et styles inline (pages sans build) ; data: pour le curseur SVG ; ws(s) même origine
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
        "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; object-src 'none'; form-action 'self'",
    ));
    res
}

fn same_origin(h: &axum::http::HeaderMap) -> bool {
    let Some(origin) = h.get(axum::http::header::ORIGIN).and_then(|v| v.to_str().ok()) else { return true };
    let host = h.get(axum::http::header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    origin.split_once("://").is_some_and(|(_, o)| o == host)
}

/// Une ligne par requête HTTP : heure, @id utilisateur (- si non connecté), méthode, chemin (sans query), statut, durée.
async fn log_request(req: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    let (method, path, t) = (req.method().clone(), req.uri().path().to_owned(), std::time::Instant::now());
    let res = next.run(req).await;
    let who = res.extensions().get::<auth::User>().map_or("-".into(), |u| format!("@{}", u.id));
    println!("{} {who} {method} {path} {} {:.1?}", chrono::Local::now().format("%H:%M:%S"), res.status().as_u16(), t.elapsed());
    res
}

fn read_cell(r: &sqlx::any::AnyRow, c: &Col) -> Value {
    match c.kind.as_str() {
        "integer" | "boolean" => json!(r.try_get::<Option<i64>, _>(c.name.as_str()).ok().flatten()),
        "decimal" => json!(r.try_get::<Option<f64>, _>(c.name.as_str()).ok().flatten()),
        _ => json!(r.try_get::<Option<String>, _>(c.name.as_str()).ok().flatten()),
    }
}

async fn list(State(pool): State<AnyPool>, State(cache): State<Cache>) -> ApiResult<Json<Value>> {
    let mut conn = pool.acquire().await.map_err(err)?;
    let cols = cached(&cache);
    let names: Vec<String> = cols.iter().map(|c| format!("`{}`", c.name)).collect();
    let rows = sqlx::query(&format!("SELECT id, {}, {} FROM leads ORDER BY id", names.join(", "), SYS_COLUMNS.join(", ")))
        .fetch_all(&mut *conn)
        .await
        .map_err(err)?;
    let out: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut m = Map::new();
            m.insert("id".into(), json!(r.get::<i64, _>("id")));
            for c in &cols {
                m.insert(c.name.clone(), read_cell(r, c));
            }
            for c in SYS_COLUMNS {
                m.insert((*c).into(), json!(r.try_get::<Option<String>, _>(*c).ok().flatten()));
            }
            Value::Object(m)
        })
        .collect();
    let mut meta: Vec<Value> = cols.iter().map(|c| json!({ "name": c.name, "type": c.kind, "default": c.default, "options": c.options, "readonly": c.readonly })).collect();
    // created_at en tête, updated_at en fin (les index de colonne du protocole temps réel ignorent les deux)
    let sys = |c: &str| json!({ "name": c, "type": "datetime", "default": null, "readonly": true });
    meta.insert(0, sys("created_at"));
    meta.push(sys("updated_at"));
    let rules = sqlx::query("SELECT value FROM _settings WHERE name = 'rules'").fetch_optional(&mut *conn).await.map_err(err)?;
    let rules: Value = rules.and_then(|r| text(&r, "value")).and_then(|r| serde_json::from_str(&r).ok()).unwrap_or(json!([]));
    Ok(Json(json!({ "columns": meta, "rows": out, "rules": rules })))
}

async fn create(State(app): State<AppState>) -> ApiResult<Json<Value>> {
    let _schema = SCHEMA.read().await;
    let mut conn = app.pool.acquire().await.map_err(err)?;
    let cols = cached(&app.cols);
    // ligne vide sans nommer de colonne (n'importe laquelle peut avoir été supprimée)
    let insert = if app.mysql { "INSERT INTO leads () VALUES ()" } else { "INSERT INTO leads DEFAULT VALUES" };
    let res = sqlx::query(insert).execute(&mut *conn).await.map_err(err)?;
    let id = last_id(&mut conn, &res).await.map_err(err)?;
    let now = now_str();
    sqlx::query("UPDATE leads SET created_at = ?, updated_at = ? WHERE id = ?").bind(&now).bind(&now).bind(id).execute(&mut *conn).await.map_err(err)?;
    let mut m = Map::new();
    m.insert("id".into(), json!(id));
    m.insert("created_at".into(), json!(now));
    m.insert("updated_at".into(), json!(now));
    for c in &cols {
        let v = match &c.default {
            Some(d) => {
                let t = parse(&c.kind, &json!(d)).map_err(err)?;
                let j = t.json();
                bind(sqlx::query(&format!("UPDATE leads SET `{}` = ? WHERE id = ?", c.name)), t)
                    .bind(id)
                    .execute(&mut *conn)
                    .await
                    .map_err(err)?;
                j
            }
            None => parse(&c.kind, &Value::Null).map_err(err)?.json(),
        };
        m.insert(c.name.clone(), v);
    }
    let row = Value::Object(m);
    app.hub.broadcast(json!({ "type": "row_add", "row": row }));
    Ok(Json(row))
}

#[derive(Deserialize)]
struct Patch {
    field: String,
    value: Value,
}

async fn update(
    State(pool): State<AnyPool>,
    State(cache): State<Cache>,
    State(hub): State<Arc<presence::Hub>>,
    Extension(user): Extension<auth::User>,
    Path(id): Path<i64>,
    Json(p): Json<Patch>,
) -> ApiResult<Json<Value>> {
    let _schema = SCHEMA.read().await;
    let t = check_cell(&cache, &hub, &user, id, &p)?;
    let out = t.json();
    let now = now_str();
    let mut conn = pool.acquire().await.map_err(err)?;
    write_cells(&mut conn, vec![(id, p.field.clone(), t)], &now).await?;
    hub.touch_lock(id, &p.field, user.id);
    hub.broadcast(json!({ "type": "cell", "id": id, "col": p.field, "value": out, "updated_at": now }));
    Ok(Json(json!({ "value": out, "updated_at": now })))
}

#[derive(Deserialize)]
struct BatchPatch {
    id: i64,
    #[serde(flatten)]
    patch: Patch,
}

const MAX_BATCH: usize = 10_000;

/// Plusieurs cellules en une requête et une transaction (coller, effacer une plage, annuler) : tout ou rien,
/// un seul UPDATE par colonne touchée, une seule diffusion `cells` aux autres sessions.
async fn update_many(
    State(pool): State<AnyPool>,
    State(cache): State<Cache>,
    State(hub): State<Arc<presence::Hub>>,
    Extension(user): Extension<auth::User>,
    Json(list): Json<Vec<BatchPatch>>,
) -> ApiResult<Json<Value>> {
    if list.len() > MAX_BATCH {
        return Err(bad(format!("{MAX_BATCH} cellules max par lot")));
    }
    let _schema = SCHEMA.read().await;
    // tout est validé avant d'écrire quoi que ce soit
    let mut cells = Vec::with_capacity(list.len());
    for b in &list {
        let t = check_cell(&cache, &hub, &user, b.id, &b.patch).map_err(|(code, m)| (code, format!("ligne {} · {} : {m}", b.id, b.patch.field)))?;
        cells.push((b.id, b.patch.field.clone(), t));
    }
    let done: Vec<Value> = cells.iter().map(|(id, col, t)| json!({ "id": id, "col": col, "value": t.json() })).collect();
    let now = now_str();
    let mut tx = pool.begin().await.map_err(err)?;
    write_cells(&mut tx, cells, &now).await?;
    tx.commit().await.map_err(err)?;
    let done: Vec<Value> = done.into_iter().map(|mut d| { d["updated_at"] = json!(now); d }).collect();
    for b in &list {
        hub.touch_lock(b.id, &b.patch.field, user.id);
    }
    hub.broadcast(json!({ "type": "cells", "cells": done }));
    Ok(Json(json!(done)))
}

/// Valide une cellule (colonne connue, modifiable, non verrouillée par un autre, valeur du bon type) sans écrire.
fn check_cell(cache: &Cache, hub: &presence::Hub, user: &auth::User, id: i64, p: &Patch) -> ApiResult<Typed> {
    // Liste blanche : le nom de colonne n'entre dans le SQL que s'il existe dans _columns.
    let col = cached(cache)
        .into_iter()
        .find(|c| c.name == p.field)
        .ok_or_else(|| bad(format!("colonne inconnue : {}", p.field)))?;
    if col.readonly {
        return Err((StatusCode::FORBIDDEN, "colonne en lecture seule".into()));
    }
    // cellule en cours d'édition par quelqu'un d'autre : refus côté serveur, pas seulement dans l'interface
    if let Some(name) = hub.locked_by_other(id, Some(&col.name), user.id) {
        return Err((StatusCode::LOCKED, format!("cellule en cours d'édition par {name}")));
    }
    let t = parse(&col.kind, &p.value).map_err(bad)?;
    check_choice(&col.kind, &col.options, &t)?;
    Ok(t)
}

/// Écrit des cellules déjà validées : un seul UPDATE par colonne,
/// `SET col = ? WHERE id IN (…)` si toutes ses valeurs sont égales, sinon `SET col = CASE id WHEN … END WHERE id IN (…)`.
/// Une même cellule répétée dans le lot : la dernière valeur l'emporte. Ligne absente → 404 (à l'appelant d'annuler la transaction).
async fn write_cells(conn: &mut AnyConnection, cells: Vec<(i64, String, Typed)>, now: &str) -> ApiResult<()> {
    let mut by_col: Vec<(String, Vec<(i64, Typed)>)> = Vec::new();
    for (id, col, t) in cells {
        let i = by_col.iter().position(|(c, _)| *c == col).unwrap_or_else(|| {
            by_col.push((col, Vec::new()));
            by_col.len() - 1
        });
        let group = &mut by_col[i].1;
        match group.iter_mut().find(|(gid, _)| *gid == id) {
            Some(slot) => slot.1 = t,
            None => group.push((id, t)),
        }
    }
    for (col, group) in by_col {
        let marks = vec!["?"; group.len()].join(",");
        let first = group[0].1.json();
        let same = group.iter().all(|(_, t)| t.json() == first);
        let ids: Vec<i64> = group.iter().map(|(id, _)| *id).collect();
        let res = if same {
            let sql = format!("UPDATE leads SET `{col}` = ?, updated_at = ? WHERE id IN ({marks})");
            let t = group.into_iter().next().unwrap().1;
            let q = bind(sqlx::query(&sql), t).bind(now);
            ids.iter().fold(q, |q, id| q.bind(*id)).execute(&mut *conn).await
        } else {
            let sql = format!("UPDATE leads SET `{col}` = CASE id {}END, updated_at = ? WHERE id IN ({marks})", "WHEN ? THEN ? ".repeat(group.len()));
            let q = group.into_iter().fold(sqlx::query(&sql), |q, (id, t)| bind(q.bind(id), t)).bind(now);
            ids.iter().fold(q, |q, id| q.bind(*id)).execute(&mut *conn).await
        }
        .map_err(err)?;
        if res.rows_affected() < ids.len() as u64 {
            return Err((StatusCode::NOT_FOUND, "ligne introuvable".into()));
        }
    }
    Ok(())
}

async fn remove(
    State(pool): State<AnyPool>,
    State(hub): State<Arc<presence::Hub>>,
    Extension(user): Extension<auth::User>,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    if let Some(name) = hub.locked_by_other(id, None, user.id) {
        return Err((StatusCode::LOCKED, format!("ligne en cours d'édition par {name}")));
    }
    if sqlx::query("DELETE FROM leads WHERE id = ?").bind(id).execute(&pool).await.map_err(err)?.rows_affected() == 0 {
        return Err((StatusCode::NOT_FOUND, "ligne introuvable".into()));
    }
    hub.broadcast(json!({ "type": "row_del", "id": id }));
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct NewCol {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    default: Value,
    #[serde(default)]
    options: Vec<String>,
    #[serde(default)]
    readonly: bool,
}

fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    !b.is_empty() && b.len() <= 64 && (b[0].is_ascii_lowercase() || b[0] == b'_') && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_')
}

async fn add_column(State(pool): State<AnyPool>, State(hub): State<Arc<presence::Hub>>, State(cache): State<Cache>, Json(c): Json<NewCol>) -> ApiResult<Json<Value>> {
    let _schema = SCHEMA.write().await;
    let name = c.name.trim().to_lowercase().replace(char::is_whitespace, "_");
    if !valid_name(&name) || reserved(&name) {
        return Err(bad("nom invalide : minuscules, chiffres, _ (commence par une lettre)"));
    }
    let sql_type = TYPES.iter().find(|(k, _)| *k == c.kind).ok_or_else(|| bad("type inconnu"))?.1;
    let options = if c.kind == "enum" { clean_options(&c.options)? } else { Vec::new() };
    let default = parse(&c.kind, &c.default).map_err(bad)?;
    check_choice(&c.kind, &options, &default)?;
    let default_text = default_text(&c.kind, &c.default, &default);
    let mut conn = pool.acquire().await.map_err(err)?;
    let cols = columns(&mut conn).await.map_err(err)?;
    if cols.iter().any(|x| x.name == name) {
        return Err(bad(format!("la colonne {name} existe déjà")));
    }
    if cols.len() >= MAX_COLUMNS {
        return Err(bad(format!("{MAX_COLUMNS} propriétés au maximum")));
    }
    // shortcut: DDL hors transaction (MySQL valide le DDL implicitement) ; si l'insert méta échoue, la colonne reste orpheline.
    sqlx::query(&format!("ALTER TABLE leads ADD COLUMN `{name}` {sql_type}")).execute(&mut *conn).await.map_err(err)?;
    let json_default = default.json();
    if default_text.is_some() || c.kind == "text" || c.kind == "enum" {
        bind(sqlx::query(&format!("UPDATE leads SET `{name}` = ?")), default).execute(&mut *conn).await.map_err(err)?;
    }
    let options_json = (!options.is_empty()).then(|| json!(options).to_string());
    sqlx::query("INSERT INTO _columns (name, kind, default_value, position, options, readonly) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(&name)
        .bind(&c.kind)
        .bind(default_text.clone())
        .bind(cols.len() as i64)
        .bind(options_json)
        .bind(c.readonly as i64)
        .execute(&mut *conn)
        .await
        .map_err(err)?;
    refresh(&pool, &cache).await?;
    hub.broadcast(json!({ "type": "schema" }));
    Ok(Json(json!({ "name": name, "type": c.kind, "default": default_text, "value": json_default, "options": options, "readonly": c.readonly })))
}

/// Reçoit la liste complète des colonnes dans le nouvel ordre.
async fn reorder(State(pool): State<AnyPool>, State(hub): State<Arc<presence::Hub>>, State(cache): State<Cache>, Json(order): Json<Vec<String>>) -> ApiResult<StatusCode> {
    let _schema = SCHEMA.write().await;
    // vérification hors transaction : une transaction SQLite qui lit puis écrit échoue (BUSY) si quelqu'un écrit entre-temps
    let mut current: Vec<String> = cached(&cache).into_iter().map(|c| c.name).collect();
    let mut wanted = order.clone();
    current.sort();
    wanted.sort();
    if current != wanted {
        return Err(bad("l'ordre doit contenir chaque colonne une seule fois"));
    }
    let mut tx = pool.begin().await.map_err(err)?;
    for (i, name) in order.iter().enumerate() {
        let res = sqlx::query("UPDATE _columns SET position = ? WHERE name = ?").bind(i as i64).bind(name).execute(&mut *tx).await.map_err(err)?;
        if res.rows_affected() != 1 {
            // colonne renommée ou supprimée depuis la vérification : on annule tout (rollback au drop de tx)
            return Err((StatusCode::CONFLICT, "les colonnes ont changé, rechargez".into()));
        }
    }
    tx.commit().await.map_err(err)?;
    refresh(&pool, &cache).await?;
    // seul l'ordre change : les pages réordonnent sans recharger les lignes
    hub.broadcast(json!({ "type": "order", "cols": order }));
    Ok(StatusCode::NO_CONTENT)
}

const OPS: &[&str] = &["eq", "neq", "contains", "gt", "lt", "empty", "notempty"];
const COLORS: &[&str] = &["green", "red", "orange", "yellow", "blue", "grey"];

#[derive(Deserialize, serde::Serialize)]
struct Rule {
    col: String,
    op: String,
    #[serde(default)]
    value: String,
    color: String,
}

/// Mise en forme conditionnelle : la liste entière est remplacée, première règle qui correspond = couleur appliquée.
async fn save_rules(State(pool): State<AnyPool>, State(hub): State<Arc<presence::Hub>>, Json(rules): Json<Vec<Rule>>) -> ApiResult<StatusCode> {
    let _schema = SCHEMA.write().await;
    if rules.len() > 200 {
        return Err(bad("200 règles max"));
    }
    let mut conn = pool.acquire().await.map_err(err)?;
    let cols = columns(&mut conn).await.map_err(err)?;
    for r in &rules {
        if !(cols.iter().any(|c| c.name == r.col) || SYS_COLUMNS.contains(&r.col.as_str())) || !OPS.contains(&r.op.as_str()) || !COLORS.contains(&r.color.as_str()) || r.value.chars().count() > 255 {
            return Err(bad(format!("règle invalide sur « {} »", r.col)));
        }
    }
    store_rules(&mut conn, &rules).await.map_err(err)?;
    hub.broadcast(json!({ "type": "schema" }));
    Ok(StatusCode::NO_CONTENT)
}

async fn load_rules(conn: &mut AnyConnection) -> Result<Vec<Rule>, sqlx::Error> {
    Ok(load_setting(conn, "rules").await?.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default())
}

async fn store_rules(conn: &mut AnyConnection, rules: &[Rule]) -> Result<(), sqlx::Error> {
    store_setting(conn, "rules", &json!(rules)).await
}

async fn load_charts(app: &AppState) -> ApiResult<Vec<Value>> {
    let mut conn = app.pool.acquire().await.map_err(err)?;
    Ok(load_setting(&mut conn, "charts").await.map_err(err)?.and_then(|v| v.as_array().cloned()).unwrap_or_default())
}

async fn store_charts(app: &AppState, charts: &[Value]) -> ApiResult<()> {
    // shortcut: lecture puis écriture non atomiques, deux ajouts simultanés peuvent en perdre un ; verrouiller load+store si l'usage devient concurrent
    let mut conn = app.pool.acquire().await.map_err(err)?;
    store_setting(&mut conn, "charts", &json!(charts)).await.map_err(err)?;
    app.hub.broadcast(json!({ "type": "charts" }));
    Ok(())
}

/// Réglage JSON de `_settings` (règles, graphes).
async fn load_setting(conn: &mut AnyConnection, name: &str) -> Result<Option<Value>, sqlx::Error> {
    let raw = sqlx::query("SELECT value FROM _settings WHERE name = ?").bind(name).fetch_optional(conn).await?;
    Ok(raw.and_then(|r| text(&r, "value")).and_then(|r| serde_json::from_str(&r).ok()))
}

async fn store_setting(conn: &mut AnyConnection, name: &str, value: &Value) -> Result<(), sqlx::Error> {
    // upsert portable SQLite/MySQL
    sqlx::query("DELETE FROM _settings WHERE name = ?").bind(name).execute(&mut *conn).await?;
    sqlx::query("INSERT INTO _settings (name, value) VALUES (?, ?)").bind(name).bind(value.to_string()).execute(&mut *conn).await?;
    Ok(())
}

async fn find_col(conn: &mut AnyConnection, name: &str) -> ApiResult<(Col, usize)> {
    let cols = columns(conn).await.map_err(err)?;
    let n = cols.len();
    cols.into_iter().find(|c| c.name == name).map(|c| (c, n)).ok_or((StatusCode::NOT_FOUND, format!("colonne inconnue : {name}")))
}

#[derive(Deserialize)]
struct EditCol {
    name: Option<String>,
    default: Option<Value>,
    options: Option<Vec<String>>,
}

/// Renomme une propriété et/ou change sa valeur par défaut (s'applique aux nouvelles lignes).
async fn edit_column(State(pool): State<AnyPool>, State(hub): State<Arc<presence::Hub>>, State(cache): State<Cache>, Path(old): Path<String>, Json(e): Json<EditCol>) -> ApiResult<Json<Value>> {
    let _schema = SCHEMA.write().await;
    let mut conn = pool.acquire().await.map_err(err)?;
    let (col, _) = find_col(&mut conn, &old).await?;
    let mut name = col.name.clone();
    if let Some(n) = e.name.map(|n| n.trim().to_lowercase().replace(char::is_whitespace, "_")).filter(|n| *n != col.name) {
        if !valid_name(&n) || reserved(&n) {
            return Err(bad("nom invalide : minuscules, chiffres, _ (commence par une lettre)"));
        }
        if columns(&mut conn).await.map_err(err)?.iter().any(|c| c.name == n) {
            return Err(bad(format!("la colonne {n} existe déjà")));
        }
        // RENAME COLUMN : SQLite ≥ 3.25, MySQL ≥ 8.0
        sqlx::query(&format!("ALTER TABLE leads RENAME COLUMN `{}` TO `{n}`", col.name)).execute(&mut *conn).await.map_err(err)?;
        sqlx::query("UPDATE _columns SET name = ? WHERE name = ?").bind(&n).bind(&col.name).execute(&mut *conn).await.map_err(err)?;
        let mut rules = load_rules(&mut conn).await.map_err(err)?;
        rules.iter_mut().filter(|r| r.col == col.name).for_each(|r| r.col = n.clone());
        store_rules(&mut conn, &rules).await.map_err(err)?;
        name = n;
    }
    let mut options = col.options.clone();
    if e.options.is_some() && col.kind != "enum" {
        return Err(bad("seule une liste de choix a des options"));
    }
    if let (Some(o), "enum") = (&e.options, col.kind.as_str()) {
        // un choix retiré reste dans les cellules qui l'ont déjà : il n'est plus proposé ni accepté
        options = clean_options(o)?;
        sqlx::query("UPDATE _columns SET options = ? WHERE name = ?").bind(json!(options).to_string()).bind(&name).execute(&mut *conn).await.map_err(err)?;
    }
    let mut default = col.default.clone();
    if col.kind == "enum" && default.as_ref().is_some_and(|d| !options.contains(d)) && e.default.is_none() {
        default = None;
        sqlx::query("UPDATE _columns SET default_value = NULL WHERE name = ?").bind(&name).execute(&mut *conn).await.map_err(err)?;
    }
    if let Some(d) = e.default {
        let t = parse(&col.kind, &d).map_err(bad)?;
        check_choice(&col.kind, &options, &t)?;
        default = default_text(&col.kind, &d, &t);
        sqlx::query("UPDATE _columns SET default_value = ? WHERE name = ?").bind(default.clone()).bind(&name).execute(&mut *conn).await.map_err(err)?;
    }
    refresh(&pool, &cache).await?;
    hub.broadcast(json!({ "type": "schema" }));
    Ok(Json(json!({ "name": name, "type": col.kind, "default": default, "options": options })))
}

/// Supprime une propriété et ses données (irréversible).
async fn drop_column(State(pool): State<AnyPool>, State(hub): State<Arc<presence::Hub>>, State(cache): State<Cache>, Path(name): Path<String>) -> ApiResult<StatusCode> {
    let _schema = SCHEMA.write().await;
    let mut conn = pool.acquire().await.map_err(err)?;
    let (col, n) = find_col(&mut conn, &name).await?;
    if n <= 1 {
        return Err(bad("impossible de supprimer la dernière propriété"));
    }
    // DROP COLUMN : SQLite ≥ 3.35, MySQL
    sqlx::query(&format!("ALTER TABLE leads DROP COLUMN `{}`", col.name)).execute(&mut *conn).await.map_err(err)?;
    sqlx::query("DELETE FROM _columns WHERE name = ?").bind(&col.name).execute(&mut *conn).await.map_err(err)?;
    let rules: Vec<Rule> = load_rules(&mut conn).await.map_err(err)?.into_iter().filter(|r| r.col != col.name).collect();
    store_rules(&mut conn, &rules).await.map_err(err)?;
    refresh(&pool, &cache).await?;
    hub.broadcast(json!({ "type": "schema" }));
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_types() {
        assert!(matches!(parse("integer", &json!("42")), Ok(Typed::Int(Some(42)))));
        assert!(parse("integer", &json!("4.2")).is_err());
        assert!(matches!(parse("decimal", &json!("3,5")), Ok(Typed::Float(Some(f))) if f == 3.5));
        assert!(matches!(parse("boolean", &json!("oui")), Ok(Typed::Int(Some(1)))));
        assert!(matches!(parse("date", &json!("2026-12-10")), Ok(Typed::Text(Some(_)))));
        assert!(parse("date", &json!("2026-13-10")).is_err());
        assert!(matches!(parse("date", &json!("5/1/2026")), Ok(Typed::Text(Some(d))) if d == "2026-01-05"));
        assert!(matches!(parse("integer", &json!("")), Ok(Typed::Int(None))));
        assert!(resolve_date("today").is_some() && resolve_date("Today + 7d").is_some() && resolve_date("today-1m").is_some());
        assert!(resolve_date("today+7x").is_none() && resolve_date("today7d").is_none() && resolve_date("yesterday").is_none() && resolve_date("today+3é").is_none() && resolve_date("todayé").is_none());
        assert_eq!(default_text("date", &json!("today + 3w"), &parse("date", &json!("today+3w")).unwrap()).as_deref(), Some("today+3w"));
        let opts = vec!["Prospect".to_string(), "Client".to_string()];
        assert!(check_choice("enum", &opts, &parse("enum", &json!("Client")).unwrap()).is_ok());
        assert!(check_choice("enum", &opts, &parse("enum", &json!("")).unwrap()).is_ok());
        assert!(check_choice("enum", &opts, &parse("enum", &json!("Autre")).unwrap()).is_err());
        assert_eq!(clean_options(&[" a ".into(), "a".into(), "".into(), "b".into()]).unwrap(), vec!["a", "b"]);
        assert!(clean_options(&["  ".into()]).is_err());
        assert!(clean_options(&vec!["x".to_string(); 1001]).is_err());
        let mut h = axum::http::HeaderMap::new();
        h.insert("host", "127.0.0.1:3100".parse().unwrap());
        assert!(same_origin(&h)); // sans Origin : outils, navigation directe
        h.insert("origin", "http://127.0.0.1:3100".parse().unwrap());
        assert!(same_origin(&h));
        h.insert("origin", "http://127.0.0.1:8790".parse().unwrap());
        assert!(!same_origin(&h)); // même site, autre port : refusé
        h.insert("origin", "null".parse().unwrap());
        assert!(!same_origin(&h));
        assert!(parse("date", &json!("2024-02-31")).is_err());
        assert!(parse("date", &json!("2024-02-29")).is_ok());
        assert!(resolve_date("today+10000y").is_none());
        assert!(reserved("rowid") && reserved("_x") && reserved("created_at") && !reserved("nom"));
        assert!(valid_name("ca_annuel") && !valid_name("x; drop") && !valid_name("1a"));
    }
}

#[cfg(test)]
mod write_cells_tests {
    use super::*;
    /// Même résultat qu'une écriture cellule par cellule : IN, CASE, doublon (dernier gagne), ligne absente.
    #[tokio::test]
    async fn grouped_update_matches_cell_by_cell() {
        sqlx::any::install_default_drivers();
        let pool = AnyPoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE leads (id INTEGER PRIMARY KEY, nom TEXT, n BIGINT, updated_at TEXT)").execute(&pool).await.unwrap();
        for i in 1..=4 {
            sqlx::query("INSERT INTO leads (id, nom, n) VALUES (?, 'x', 0)").bind(i as i64).execute(&pool).await.unwrap();
        }
        let txt = |s: &str| Typed::Text(Some(s.into()));
        let mut conn = pool.acquire().await.unwrap();
        let cells = vec![
            (1, "nom".into(), txt("a")),
            (2, "nom".into(), txt("b")),
            (1, "nom".into(), txt("a2")), // doublon : dernière valeur
            (3, "n".into(), Typed::Int(Some(7))),
            (4, "n".into(), Typed::Int(Some(7))), // même valeur partout : chemin IN
            (2, "n".into(), Typed::Int(None)),
        ];
        write_cells(&mut conn, cells, "T").await.unwrap();
        let rows: Vec<(i64, String, Option<i64>, Option<String>)> =
            sqlx::query_as("SELECT id, nom, n, updated_at FROM leads ORDER BY id").fetch_all(&mut *conn).await.unwrap();
        assert_eq!(rows, vec![
            (1, "a2".into(), Some(0), Some("T".into())),
            (2, "b".into(), None, Some("T".into())),
            (3, "x".into(), Some(7), Some("T".into())),
            (4, "x".into(), Some(7), Some("T".into())),
        ]);
        write_cells(&mut conn, vec![(1, "n".into(), Typed::Int(Some(1)))], "T").await.unwrap(); // un seul : IN
        let e = write_cells(&mut conn, vec![(1, "nom".into(), txt("z")), (99, "nom".into(), txt("z"))], "T").await.unwrap_err();
        assert_eq!(e.0, StatusCode::NOT_FOUND);
    }
}
