//! Front intégré au binaire : les fichiers de `static/` sont compilés dedans (release), aucun dossier à déployer.
//! En debug (`cargo run`), ils sont relus sur le disque à chaque requête : on modifie le HTML sans recompiler.

use axum::{
    http::{header, StatusCode, Uri},
    response::{IntoResponse, Response},
};

macro_rules! assets {
    ($($path:literal => $mime:literal),* $(,)?) => {
        /// (chemin servi, type MIME, contenu compilé)
        const ASSETS: &[(&str, &str, &[u8])] = &[$(($path, $mime, include_bytes!(concat!("../static/", $path)))),*];
    };
}

assets! {
    "index.html" => "text/html; charset=utf-8",
    "insight.html" => "text/html; charset=utf-8",
    "api.html" => "text/html; charset=utf-8",
    "login.html" => "text/html; charset=utf-8",
    "app.css" => "text/css; charset=utf-8",
    "app.js" => "text/javascript; charset=utf-8",
    "vendor/chart.umd.min.js" => "text/javascript; charset=utf-8",
}

/// Sert un fichier du front ; seuls les chemins de la liste existent (pas de parcours de dossier possible).
pub async fn asset(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    let Some((name, mime, embedded)) = ASSETS.iter().find(|(p, ..)| *p == path) else {
        return (StatusCode::NOT_FOUND, "introuvable").into_response();
    };
    let body: Vec<u8> = if cfg!(debug_assertions) {
        std::fs::read(format!("static/{name}")).unwrap_or_else(|_| embedded.to_vec())
    } else {
        embedded.to_vec()
    };
    ([(header::CONTENT_TYPE, *mime)], body).into_response()
}
