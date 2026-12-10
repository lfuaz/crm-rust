//! Portail d'authentification : comptes (mot de passe argon2), sessions en base, cookie HttpOnly.

use std::time::{SystemTime, UNIX_EPOCH};

use argon2::{
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{AnyPool, Row};

use crate::{bad, err, ApiResult, AppState};

const COOKIE: &str = "sid";
const SESSION_DAYS: i64 = 30;
/// Couleurs attribuées aux comptes (curseurs partagés à venir).
const PALETTE: &[&str] = &["#e11d48", "#2563eb", "#16a34a", "#d97706", "#7c3aed", "#0891b2", "#db2777", "#65a30d"];

#[derive(Clone, serde::Serialize)]
pub struct User {
    pub id: i64,
    pub email: String,
    pub name: String,
    pub color: String,
}

pub fn ddl(id_col: &str) -> Vec<String> {
    vec![
        format!("CREATE TABLE IF NOT EXISTS users (id {id_col}, email VARCHAR(255) NOT NULL UNIQUE, name VARCHAR(100) NOT NULL, password_hash VARCHAR(255) NOT NULL, color VARCHAR(16) NOT NULL)"),
        // seul le SHA-256 du jeton est stocké : une fuite de la base ne donne pas de session valide
        "CREATE TABLE IF NOT EXISTS sessions (token_hash VARCHAR(64) PRIMARY KEY, user_id BIGINT NOT NULL, expires BIGINT NOT NULL)".into(),
        // jetons API (Authorization: Bearer) : même principe, seul le hash est stocké, sans expiration (révocables)
        format!("CREATE TABLE IF NOT EXISTS api_tokens (id {id_col}, user_id BIGINT NOT NULL, name VARCHAR(100) NOT NULL, token_hash VARCHAR(64) NOT NULL UNIQUE, prefix VARCHAR(16) NOT NULL, created BIGINT NOT NULL)"),
    ]
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::getrandom(&mut b).expect("générateur aléatoire du système");
    b
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn token_hash(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

fn hash_password(pw: &str) -> Result<String, String> {
    let salt = SaltString::encode_b64(&random_bytes::<16>()).map_err(|e| e.to_string())?;
    Argon2::default().hash_password(pw.as_bytes(), &salt).map(|h| h.to_string()).map_err(|e| e.to_string())
}

fn verify_password(pw: &str, stored: &str) -> bool {
    PasswordHash::new(stored).is_ok_and(|h| Argon2::default().verify_password(pw.as_bytes(), &h).is_ok())
}

fn cookie_value(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == COOKIE)
        .map(|(_, v)| v.to_string())
}

fn set_cookie(value: &str, max_age: i64) -> HeaderValue {
    // COOKIE_SECURE=1 en production (HTTPS) ; absent en local http://127.0.0.1
    let secure = if std::env::var("COOKIE_SECURE").is_ok_and(|v| v == "1") { "; Secure" } else { "" };
    HeaderValue::from_str(&format!("{COOKIE}={value}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age}{secure}")).unwrap()
}

async fn user_from_cookie(pool: &AnyPool, headers: &HeaderMap) -> Option<User> {
    let token = cookie_value(headers)?;
    let row = sqlx::query("SELECT u.id, u.email, u.name, u.color FROM sessions s JOIN users u ON u.id = s.user_id WHERE s.token_hash = ? AND s.expires > ?")
        .bind(token_hash(&token))
        .bind(now())
        .fetch_optional(pool)
        .await
        .ok()??;
    Some(User { id: row.get("id"), email: row.get("email"), name: row.get("name"), color: row.get("color") })
}

async fn user_from_bearer(pool: &AnyPool, headers: &HeaderMap) -> Option<User> {
    let token = headers.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")?.trim();
    let row = sqlx::query("SELECT u.id, u.email, u.name, u.color FROM api_tokens t JOIN users u ON u.id = t.user_id WHERE t.token_hash = ?")
        .bind(token_hash(token))
        .fetch_optional(pool)
        .await
        .ok()??;
    Some(User { id: row.get("id"), email: row.get("email"), name: row.get("name"), color: row.get("color") })
}

/// Middleware : sans session (cookie) ni jeton API (Bearer) valide, 401 sur l'API et /mcp, redirection vers le portail pour les pages.
pub async fn require_auth(State(app): State<AppState>, mut req: Request, next: Next) -> Response {
    let user = match user_from_cookie(&app.pool, req.headers()).await {
        Some(u) => Some(u),
        None => user_from_bearer(&app.pool, req.headers()).await,
    };
    match user {
        Some(user) => {
            req.extensions_mut().insert(user.clone());
            let mut res = next.run(req).await;
            res.extensions_mut().insert(user); // lu par le log des requêtes, posé en couche extérieure
            res
        }
        None if req.uri().path().starts_with("/api/") || req.uri().path() == "/mcp" => (StatusCode::UNAUTHORIZED, "non connecté").into_response(),
        None => Redirect::to("/login.html").into_response(),
    }
}

async fn open_session(pool: &AnyPool, user_id: i64) -> ApiResult<HeaderValue> {
    let token = hex(&random_bytes::<32>());
    sqlx::query("DELETE FROM sessions WHERE expires <= ?").bind(now()).execute(pool).await.map_err(err)?;
    sqlx::query("INSERT INTO sessions (token_hash, user_id, expires) VALUES (?, ?, ?)")
        .bind(token_hash(&token))
        .bind(user_id)
        .bind(now() + SESSION_DAYS * 86400)
        .execute(pool)
        .await
        .map_err(err)?;
    Ok(set_cookie(&token, SESSION_DAYS * 86400))
}

#[derive(Deserialize)]
pub struct Login {
    email: String,
    password: String,
}

/// Anti force brute : au-delà de MAX_FAILS échecs sur un même email, refus pendant LOCKOUT (mémoire du processus).
const MAX_FAILS: u32 = 5;
const LOCKOUT: std::time::Duration = std::time::Duration::from_secs(60);
static FAILS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, (u32, std::time::Instant)>>> = std::sync::LazyLock::new(Default::default);
/// Hash factice vérifié quand l'email est inconnu : même durée de réponse (pas d'énumération par le temps).
static DUMMY_HASH: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| hash_password("mot-de-passe-factice").unwrap());

fn locked_out(email: &str) -> bool {
    let mut f = FAILS.lock().unwrap();
    f.retain(|_, (_, at)| at.elapsed() < LOCKOUT); // purge : la table ne grossit pas indéfiniment
    f.get(email).is_some_and(|(n, _)| *n >= MAX_FAILS)
}

fn record_fail(email: &str) {
    let mut f = FAILS.lock().unwrap();
    f.retain(|_, (_, at)| at.elapsed() < LOCKOUT);
    let e = f.entry(email.to_string()).or_insert((0, std::time::Instant::now()));
    e.0 += 1;
    e.1 = std::time::Instant::now();
}

pub async fn login(State(app): State<AppState>, Json(l): Json<Login>) -> ApiResult<Response> {
    let email = l.email.trim().to_lowercase();
    if locked_out(&email) {
        return Err((StatusCode::TOO_MANY_REQUESTS, "trop d'essais, réessayez dans une minute".into()));
    }
    let row = sqlx::query("SELECT id, password_hash FROM users WHERE email = ?").bind(&email).fetch_optional(&app.pool).await.map_err(err)?;
    // même message et même durée que le compte existe ou non (pas d'énumération des emails)
    let denied = (StatusCode::UNAUTHORIZED, "email ou mot de passe incorrect".to_string());
    let hash: String = row.as_ref().map_or_else(|| DUMMY_HASH.clone(), |r| r.get("password_hash"));
    let pw = l.password;
    // argon2 coûte ~50 ms de CPU : hors du thread async
    let ok = tokio::task::spawn_blocking(move || verify_password(&pw, &hash)).await.map_err(err)?;
    let Some(row) = row.filter(|_| ok) else {
        record_fail(&email);
        return Err(denied);
    };
    FAILS.lock().unwrap().remove(&email);
    let cookie = open_session(&app.pool, row.get("id")).await?;
    Ok(([(header::SET_COOKIE, cookie)], StatusCode::NO_CONTENT).into_response())
}

#[derive(Deserialize)]
pub struct Register {
    email: String,
    name: String,
    password: String,
}

/// Inscription ouverte seulement pour le tout premier compte, ou si ALLOW_SIGNUP=1.
async fn signup_open(pool: &AnyPool) -> Result<bool, sqlx::Error> {
    if std::env::var("ALLOW_SIGNUP").is_ok_and(|v| v == "1") {
        return Ok(true);
    }
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users").fetch_one(pool).await?;
    Ok(n == 0)
}

pub async fn register(State(app): State<AppState>, Json(r): Json<Register>) -> ApiResult<Response> {
    if !signup_open(&app.pool).await.map_err(err)? {
        return Err((StatusCode::FORBIDDEN, "inscriptions fermées".into()));
    }
    let email = r.email.trim().to_lowercase();
    let name = r.name.trim().to_string();
    if email.len() > 255 || !email.contains('@') || email.starts_with('@') || email.ends_with('@') {
        return Err(bad("email invalide"));
    }
    if name.is_empty() || name.chars().count() > 100 {
        return Err(bad("nom requis (100 caractères max)"));
    }
    if r.password.chars().count() < 10 || r.password.len() > 256 {
        return Err(bad("mot de passe : 10 caractères minimum"));
    }
    let pw = r.password;
    let hash = tokio::task::spawn_blocking(move || hash_password(&pw)).await.map_err(err)?.map_err(err)?;
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users").fetch_one(&app.pool).await.map_err(err)?;
    let color = PALETTE[n as usize % PALETTE.len()];
    let mut conn = app.pool.acquire().await.map_err(err)?;
    let res = sqlx::query("INSERT INTO users (email, name, password_hash, color) VALUES (?, ?, ?, ?)")
        .bind(&email)
        .bind(&name)
        .bind(&hash)
        .bind(color)
        .execute(&mut *conn)
        .await
        .map_err(|e| if e.to_string().to_lowercase().contains("unique") || e.to_string().contains("Duplicate") { bad("email déjà utilisé") } else { err(e) })?;
    let id = crate::last_id(&mut conn, &res).await.map_err(err)?;
    drop(conn);
    let cookie = open_session(&app.pool, id).await?;
    Ok(([(header::SET_COOKIE, cookie)], StatusCode::NO_CONTENT).into_response())
}

pub async fn logout(State(app): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    if let Some(token) = cookie_value(&headers) {
        sqlx::query("DELETE FROM sessions WHERE token_hash = ?").bind(token_hash(&token)).execute(&app.pool).await.map_err(err)?;
    }
    Ok(([(header::SET_COOKIE, set_cookie("", 0))], StatusCode::NO_CONTENT).into_response())
}

/// État du portail : utilisé par login.html (inscription possible ?) et index.html (qui suis-je ?).
pub async fn me(State(app): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = user_from_cookie(&app.pool, &headers).await;
    Ok(Json(json!({ "user": user, "signup": signup_open(&app.pool).await.map_err(err)? })))
}

const MAX_TOKENS: i64 = 20;

/// Jetons API de l'utilisateur connecté (jamais le jeton lui-même : seulement son début).
pub async fn list_tokens(State(app): State<AppState>, axum::Extension(user): axum::Extension<User>) -> ApiResult<Json<Value>> {
    let rows = sqlx::query("SELECT id, name, prefix, created FROM api_tokens WHERE user_id = ? ORDER BY id")
        .bind(user.id)
        .fetch_all(&app.pool)
        .await
        .map_err(err)?;
    let out: Vec<Value> = rows
        .iter()
        .map(|r| json!({ "id": r.get::<i64, _>("id"), "name": r.get::<String, _>("name"), "prefix": r.get::<String, _>("prefix"), "created": r.get::<i64, _>("created") }))
        .collect();
    Ok(Json(json!(out)))
}

#[derive(Deserialize)]
pub struct NewToken {
    name: String,
}

/// Crée un jeton : renvoyé en clair une seule fois.
pub async fn create_token(State(app): State<AppState>, axum::Extension(user): axum::Extension<User>, Json(t): Json<NewToken>) -> ApiResult<Json<Value>> {
    let name = t.name.trim().to_string();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(bad("nom requis (100 caractères max)"));
    }
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM api_tokens WHERE user_id = ?").bind(user.id).fetch_one(&app.pool).await.map_err(err)?;
    if n >= MAX_TOKENS {
        return Err(bad(format!("{MAX_TOKENS} jetons maximum : révoquez-en un")));
    }
    let token = format!("crm_{}", hex(&random_bytes::<32>()));
    let prefix = token[..10].to_string();
    sqlx::query("INSERT INTO api_tokens (user_id, name, token_hash, prefix, created) VALUES (?, ?, ?, ?, ?)")
        .bind(user.id)
        .bind(&name)
        .bind(token_hash(&token))
        .bind(&prefix)
        .bind(now())
        .execute(&app.pool)
        .await
        .map_err(err)?;
    Ok(Json(json!({ "token": token, "name": name, "prefix": prefix })))
}

pub async fn delete_token(State(app): State<AppState>, axum::Extension(user): axum::Extension<User>, axum::extract::Path(id): axum::extract::Path<i64>) -> ApiResult<StatusCode> {
    // user_id dans le WHERE : on ne révoque que ses propres jetons
    let res = sqlx::query("DELETE FROM api_tokens WHERE id = ? AND user_id = ?").bind(id).bind(user.id).execute(&app.pool).await.map_err(err)?;
    if res.rows_affected() == 0 {
        return Err((StatusCode::NOT_FOUND, "jeton introuvable".into()));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Commande d'administration `crm-rust create-user <identifiant> <nom> <mot de passe>` :
/// crée un compte sans passer par le portail (ni ses règles de format), pour amorcer un accès.
pub async fn create_user_cli(pool: &AnyPool, login: &str, name: &str, password: &str) -> Result<(), String> {
    let hash = hash_password(password)?;
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users").fetch_one(pool).await.map_err(|e| e.to_string())?;
    sqlx::query("INSERT INTO users (email, name, password_hash, color) VALUES (?, ?, ?, ?)")
        .bind(login.trim().to_lowercase())
        .bind(name)
        .bind(hash)
        .bind(PALETTE[n as usize % PALETTE.len()])
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn password_roundtrip() {
        let h = hash_password("correct horse battery").unwrap();
        assert!(verify_password("correct horse battery", &h));
        assert!(!verify_password("mauvais", &h));
        assert!(!verify_password("x", "pas un hash"));
    }
    #[test]
    fn cookie_parse() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, HeaderValue::from_static("a=1; sid=abc; b=2"));
        assert_eq!(cookie_value(&h).as_deref(), Some("abc"));
    }
}
