//! Serveur MCP (transport HTTP « streamable », réponses JSON simples) sur POST /mcp.
//! Authentification : jeton API en `Authorization: Bearer crm_…` (créé dans le menu profil → API & MCP).
//! Simple adaptateur : les outils sont les opérations déclarées dans `src/ops.rs`.

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde_json::{json, Value};

use crate::{auth::User, AppState};

const PROTOCOL: &str = "2025-06-18";

pub async fn handle(State(app): State<AppState>, Extension(user): Extension<User>, Json(req): Json<Value>) -> Response {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    // notification ou réponse du client : rien à répondre
    let Some(id) = id else { return StatusCode::ACCEPTED.into_response() };
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": req.pointer("/params/protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "crm-rust", "version": env!("CARGO_PKG_VERSION") },
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": crate::ops::tools() })),
        "tools/call" => {
            let name = req.pointer("/params/name").and_then(Value::as_str).unwrap_or("");
            let args = req.pointer("/params/arguments").cloned().unwrap_or(json!({}));
            // erreur d'outil : rendue au modèle (isError), pas une erreur de protocole
            Ok(match crate::ops::call(&app, &user, name, &args).await {
                Ok(v) => json!({ "content": [{ "type": "text", "text": v.to_string() }] }),
                Err(e) => json!({ "content": [{ "type": "text", "text": e }], "isError": true }),
            })
        }
        _ => Err(json!({ "code": -32601, "message": format!("méthode inconnue : {method}") })),
    };
    Json(match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": e }),
    })
    .into_response()
}

