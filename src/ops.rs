//! Registre des opérations du CRM : chaque fonctionnalité est déclarée ici une seule fois
//! (nom, description, schéma d'entrée, exécution) et toutes les interfaces la suivent :
//! outils MCP (`src/mcp.rs`) et REST générique `POST /api/op/{name}` (`GET /api/ops` pour la liste).
//! Les opérations appellent les handlers REST historiques : mêmes validations, verrous et diffusion temps réel.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde_json::{json, Value};

use crate::{auth::User, AppState};

/// Interface REST générique : le corps JSON = les arguments de l'opération.
pub async fn rest(State(app): State<AppState>, Extension(user): Extension<User>, Path(name): Path<String>, body: Option<Json<Value>>) -> Response {
    if !names().any(|n| n == name) {
        return (StatusCode::NOT_FOUND, format!("opération inconnue : {name}")).into_response();
    }
    match call(&app, &user, &name, &body.map(|b| b.0).unwrap_or(json!({}))).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e).into_response(),
    }
}

pub async fn list_ops() -> Json<Value> {
    Json(tools())
}

fn names() -> impl Iterator<Item = String> {
    tools().as_array().cloned().unwrap_or_default().into_iter().filter_map(|t| t["name"].as_str().map(String::from))
}

pub fn tools() -> Value {
    json!([
        {
            "name": "list_leads",
            "description": "Liste les leads du CRM et la description des colonnes (nom, type, choix possibles, lecture seule). `search` filtre les lignes dont une valeur contient le texte (insensible à la casse).",
            "inputSchema": { "type": "object", "properties": {
                "search": { "type": "string" },
                "limit": { "type": "integer", "description": "100 par défaut, 1000 max" }
            } }
        },
        {
            "name": "create_lead",
            "description": "Crée un lead. `fields` : objet { colonne: valeur } (colonnes données par list_leads) ; les colonnes absentes prennent leur valeur par défaut.",
            "inputSchema": { "type": "object", "properties": { "fields": { "type": "object" } } }
        },
        {
            "name": "update_lead",
            "description": "Modifie des champs d'un lead. `fields` : objet { colonne: valeur } ; null vide la cellule.",
            "inputSchema": { "type": "object", "properties": { "id": { "type": "integer" }, "fields": { "type": "object" } }, "required": ["id", "fields"] }
        },
        {
            "name": "delete_lead",
            "description": "Supprime un lead (irréversible).",
            "inputSchema": { "type": "object", "properties": { "id": { "type": "integer" } }, "required": ["id"] }
        },
        {
            "name": "add_column",
            "description": "Ajoute une propriété (colonne). Nom : minuscules, chiffres, _ (les espaces deviennent _). `options` : choix possibles d'un enum.",
            "inputSchema": { "type": "object", "properties": {
                "name": { "type": "string" },
                "type": { "type": "string", "enum": ["text", "integer", "decimal", "boolean", "date", "enum"] },
                "default": { "description": "valeur des nouvelles lignes" },
                "options": { "type": "array", "items": { "type": "string" } },
                "readonly": { "type": "boolean" }
            }, "required": ["name", "type"] }
        },
        {
            "name": "edit_column",
            "description": "Renomme une colonne et/ou change sa valeur par défaut ou ses choix (enum). Champs absents = inchangés.",
            "inputSchema": { "type": "object", "properties": {
                "column": { "type": "string", "description": "nom actuel" },
                "name": { "type": "string", "description": "nouveau nom" },
                "default": {},
                "options": { "type": "array", "items": { "type": "string" } }
            }, "required": ["column"] }
        },
        {
            "name": "reorder_columns",
            "description": "Fixe l'ordre d'affichage des colonnes : liste complète des noms dans le nouvel ordre.",
            "inputSchema": { "type": "object", "properties": { "order": { "type": "array", "items": { "type": "string" } } }, "required": ["order"] }
        },
        {
            "name": "save_rules",
            "description": "Remplace TOUTE la liste des règles de mise en forme conditionnelle (lire d'abord les règles actuelles dans list_leads → `rules`). Première règle qui correspond = couleur de la ligne. `op` : eq, neq, contains, gt, lt, empty, notempty.",
            "inputSchema": { "type": "object", "properties": { "rules": { "type": "array", "items": { "type": "object", "properties": {
                "col": { "type": "string" }, "op": { "type": "string" }, "value": { "type": "string" }, "color": { "type": "string", "enum": ["green", "red", "orange", "yellow", "blue", "grey"] }
            }, "required": ["col", "op", "color"] } } }, "required": ["rules"] }
        },
        {
            "name": "list_charts",
            "description": "Liste les graphes personnalisés affichés sur la page Insight (avec leur id).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "add_chart",
            "description": "Ajoute un graphe sur la page Insight, calculé en direct sur les leads (période choisie sur la page, selon created_at). Exemples : leads par statut en camembert { title, type: \"pie\", group_by: \"statuts\" } ; chiffre d'affaires par mois { type: \"line\", group_by: \"created_at\", period: \"month\", metric: \"sum\", value: \"chiffre_affaire\" }.",
            "inputSchema": { "type": "object", "properties": {
                "title": { "type": "string" },
                "type": { "type": "string", "enum": ["bar", "hbar", "line", "pie", "doughnut"] },
                "group_by": { "type": "string", "description": "colonne qui forme les catégories (ou l'axe du temps pour une date)" },
                "period": { "type": "string", "enum": ["day", "week", "month", "year"], "description": "regroupement d'une colonne date ; défaut month" },
                "metric": { "type": "string", "enum": ["count", "sum", "avg"], "description": "défaut count (nombre de leads)" },
                "value": { "type": "string", "description": "colonne numérique pour sum/avg (les textes numériques sont acceptés)" },
                "where": { "type": "object", "description": "filtre d'égalité { colonne: valeur } (toutes doivent correspondre)" },
                "limit": { "type": "integer", "description": "catégories max, les autres regroupées en « Autres » ; défaut 12" },
                "wide": { "type": "boolean", "description": "pleine largeur" }
            }, "required": ["title", "type", "group_by"] }
        },
        {
            "name": "delete_chart",
            "description": "Supprime un graphe personnalisé de la page Insight.",
            "inputSchema": { "type": "object", "properties": { "id": { "type": "integer" } }, "required": ["id"] }
        }
    ])
}

fn msg((_, m): (StatusCode, String)) -> String {
    m
}

fn row_id(args: &Value) -> Result<i64, String> {
    args.get("id").and_then(Value::as_i64).ok_or_else(|| "`id` (entier) requis".to_string())
}

/// Écrit chaque champ par le handler PATCH ; s'arrête à la première erreur (nommée).
async fn set_fields(app: &AppState, user: &User, id: i64, fields: &Value) -> Result<(), String> {
    let Some(fields) = fields.as_object() else { return Err("`fields` doit être un objet".into()) };
    for (field, value) in fields {
        let p = crate::Patch { field: field.clone(), value: value.clone() };
        let _ = crate::update(State(app.pool.clone()), State(app.cols.clone()), State(app.hub.clone()), Extension(user.clone()), Path(id), Json(p))
            .await
            .map_err(|e| format!("{field} : {}", msg(e)))?;
    }
    Ok(())
}

pub async fn call(app: &AppState, user: &User, name: &str, args: &Value) -> Result<Value, String> {
    match name {
        "list_leads" => {
            let Json(mut data) = crate::list(State(app.pool.clone()), State(app.cols.clone())).await.map_err(msg)?;
            let q = args.get("search").and_then(Value::as_str).unwrap_or("").to_lowercase();
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(100).min(1000) as usize;
            let rows = data["rows"].as_array().cloned().unwrap_or_default();
            let total = rows.len();
            let hit = |r: &Value| q.is_empty() || r.as_object().is_some_and(|o| o.values().any(|v| v.to_string().to_lowercase().contains(&q)));
            let rows: Vec<Value> = rows.into_iter().filter(hit).take(limit).collect();
            data["rows"] = json!(rows);
            data["total"] = json!(total);
            Ok(data)
        }
        "create_lead" => {
            let Json(row) = crate::create(State(app.clone())).await.map_err(msg)?;
            let id = row["id"].as_i64().unwrap_or_default();
            if let Some(f) = args.get("fields") {
                set_fields(app, user, id, f).await.map_err(|e| format!("lead {id} créé, mais {e}"))?;
            }
            Ok(json!({ "id": id }))
        }
        "update_lead" => {
            let id = row_id(args)?;
            set_fields(app, user, id, args.get("fields").unwrap_or(&Value::Null)).await?;
            Ok(json!({ "id": id, "ok": true }))
        }
        "delete_lead" => {
            let id = row_id(args)?;
            crate::remove(State(app.pool.clone()), State(app.hub.clone()), Extension(user.clone()), Path(id)).await.map_err(msg)?;
            Ok(json!({ "id": id, "deleted": true }))
        }
        "add_column" => {
            let c = serde_json::from_value(args.clone()).map_err(|e| e.to_string())?;
            let Json(col) = crate::add_column(State(app.pool.clone()), State(app.hub.clone()), State(app.cols.clone()), Json(c)).await.map_err(msg)?;
            Ok(col)
        }
        "edit_column" => {
            let old = args.get("column").and_then(Value::as_str).ok_or("`column` manquant")?.to_string();
            let e = serde_json::from_value(args.clone()).map_err(|e| e.to_string())?;
            let Json(col) = crate::edit_column(State(app.pool.clone()), State(app.hub.clone()), State(app.cols.clone()), Path(old), Json(e)).await.map_err(msg)?;
            Ok(col)
        }
        "reorder_columns" => {
            let order = serde_json::from_value(args.get("order").cloned().unwrap_or_default()).map_err(|e| format!("`order` : {e}"))?;
            crate::reorder(State(app.pool.clone()), State(app.hub.clone()), State(app.cols.clone()), Json(order)).await.map_err(msg)?;
            Ok(json!({ "ok": true }))
        }
        "save_rules" => {
            let rules = serde_json::from_value(args.get("rules").cloned().unwrap_or_default()).map_err(|e| format!("`rules` : {e}"))?;
            crate::save_rules(State(app.pool.clone()), State(app.hub.clone()), Json(rules)).await.map_err(msg)?;
            Ok(json!({ "ok": true }))
        }
        "list_charts" => Ok(json!(crate::load_charts(app).await.map_err(msg)?)),
        "add_chart" => {
            let mut c = chart_spec(app, args)?;
            let mut charts = crate::load_charts(app).await.map_err(msg)?;
            if charts.len() >= 50 {
                return Err("50 graphes max : supprimez-en un".into());
            }
            let id = charts.iter().filter_map(|c| c["id"].as_i64()).max().unwrap_or(0) + 1;
            c["id"] = json!(id);
            charts.push(c);
            crate::store_charts(app, &charts).await.map_err(msg)?;
            Ok(json!({ "id": id }))
        }
        "delete_chart" => {
            let id = row_id(args)?;
            let mut charts = crate::load_charts(app).await.map_err(msg)?;
            let n = charts.len();
            charts.retain(|c| c["id"].as_i64() != Some(id));
            if charts.len() == n {
                return Err(format!("graphe {id} introuvable"));
            }
            crate::store_charts(app, &charts).await.map_err(msg)?;
            Ok(json!({ "id": id, "deleted": true }))
        }
        _ => Err(format!("outil inconnu : {name}")),
    }
}

/// Valide un graphe et n'en garde que les champs connus (le front le rend tel quel).
fn chart_spec(app: &AppState, a: &Value) -> Result<Value, String> {
    let cols: Vec<String> = app.cols.read().unwrap().iter().map(|c| c.name.clone()).chain(crate::SYS_COLUMNS.iter().map(|c| c.to_string())).collect();
    let col = |k: &str| -> Result<Option<String>, String> {
        match a.get(k).and_then(Value::as_str) {
            None => Ok(None),
            Some(c) if cols.iter().any(|x| x == c) => Ok(Some(c.to_string())),
            Some(c) => Err(format!("`{k}` : colonne inconnue « {c} »")),
        }
    };
    let pick = |k: &str, allowed: &[&str], def: &str| -> Result<String, String> {
        let v = a.get(k).and_then(Value::as_str).unwrap_or(def);
        if allowed.contains(&v) { Ok(v.to_string()) } else { Err(format!("`{k}` : valeurs possibles {allowed:?}")) }
    };
    let title = a.get("title").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty() && t.chars().count() <= 100).ok_or("`title` requis (100 caractères max)")?;
    let group_by = col("group_by")?.ok_or("`group_by` requis")?;
    let metric = pick("metric", &["count", "sum", "avg"], "count")?;
    let value = col("value")?;
    if metric != "count" && value.is_none() {
        return Err(format!("`value` (colonne numérique) requis pour metric {metric}"));
    }
    let mut filter = serde_json::Map::new();
    for (k, v) in a.get("where").and_then(Value::as_object).into_iter().flatten() {
        if !cols.contains(k) {
            return Err(format!("`where` : colonne inconnue « {k} »"));
        }
        filter.insert(k.clone(), v.clone());
    }
    Ok(json!({
        "title": title,
        "type": pick("type", &["bar", "hbar", "line", "pie", "doughnut"], "bar")?,
        "group_by": group_by,
        "period": pick("period", &["day", "week", "month", "year"], "month")?,
        "metric": metric,
        "value": value,
        "where": filter,
        "limit": a.get("limit").and_then(Value::as_u64).unwrap_or(12).clamp(1, 100),
        "wide": a.get("wide").and_then(Value::as_bool).unwrap_or(false),
    }))
}
