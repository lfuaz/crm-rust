//! Banc d'essai : écrire N cellules, trois stratégies, même pilote que l'app (sqlx Any).
//!   A  N UPDATE en autocommit (l'ancien comportement : un PATCH par cellule)
//!   B  N UPDATE dans une transaction (PATCH /api/leads/batch actuel)
//!   C  un seul UPDATE : `CASE id WHEN … THEN …` (valeurs distinctes) ou `WHERE id IN (…)` (même valeur)
//! Travaille sur une table jetable `bench_cells`, supprimée à la fin.
//!   DATABASE_URL=sqlite:///tmp/x.db cargo run --release --example bench_batch
use std::time::Instant;

use sqlx::{any::AnyPoolOptions, AnyPool};

const ROWS: i64 = 10_000;
const RUNS: usize = 5;

async fn a(pool: &AnyPool, ids: &[i64], vals: &[String]) {
    for (id, v) in ids.iter().zip(vals) {
        sqlx::query("UPDATE bench_cells SET nom = ?, updated_at = ? WHERE id = ?").bind(v).bind("2026-12-10 00:00:00").bind(id).execute(pool).await.unwrap();
    }
}

async fn b(pool: &AnyPool, ids: &[i64], vals: &[String]) {
    let mut tx = pool.begin().await.unwrap();
    for (id, v) in ids.iter().zip(vals) {
        sqlx::query("UPDATE bench_cells SET nom = ?, updated_at = ? WHERE id = ?").bind(v).bind("2026-12-10 00:00:00").bind(id).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
}

async fn c(pool: &AnyPool, ids: &[i64], vals: &[String], same: bool) {
    let marks = vec!["?"; ids.len()].join(",");
    let sql = if same {
        format!("UPDATE bench_cells SET nom = ?, updated_at = ? WHERE id IN ({marks})")
    } else {
        format!("UPDATE bench_cells SET nom = CASE id {} END, updated_at = ? WHERE id IN ({marks})", "WHEN ? THEN ? ".repeat(ids.len()))
    };
    let mut q = sqlx::query(&sql);
    if same {
        q = q.bind(&vals[0]);
    } else {
        for (id, v) in ids.iter().zip(vals) {
            q = q.bind(id).bind(v);
        }
    }
    q = q.bind("2026-12-10 00:00:00");
    for id in ids {
        q = q.bind(id);
    }
    q.execute(pool).await.unwrap();
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

#[tokio::main]
async fn main() {
    sqlx::any::install_default_drivers();
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let mysql = url.starts_with("mysql");
    let pool = AnyPoolOptions::new().max_connections(1).connect(&url).await.unwrap();
    let id_col = if mysql { "BIGINT PRIMARY KEY AUTO_INCREMENT" } else { "INTEGER PRIMARY KEY AUTOINCREMENT" };
    sqlx::query("DROP TABLE IF EXISTS bench_cells").execute(&pool).await.unwrap();
    sqlx::query(&format!("CREATE TABLE bench_cells (id {id_col}, nom VARCHAR(255), updated_at VARCHAR(19))")).execute(&pool).await.unwrap();
    if !mysql {
        sqlx::query("PRAGMA journal_mode=WAL").execute(&pool).await.unwrap(); // comme l'app
    }
    let mut tx = pool.begin().await.unwrap();
    for _ in 0..ROWS {
        sqlx::query("INSERT INTO bench_cells (nom) VALUES ('x')").execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();

    println!("base: {}", if mysql { "MySQL" } else { "SQLite" });
    println!("{:>6} {:>9} | {:>10} {:>10} {:>10} | C vs B", "N", "valeurs", "A (ms)", "B (ms)", "C (ms)");
    for n in [10usize, 100, 1000, 5000] {
        for same in [true, false] {
            let ids: Vec<i64> = (0..n as i64).map(|i| 1 + i * (ROWS / n as i64)).collect(); // lignes éparpillées
            let mut t = [vec![], vec![], vec![]];
            for run in 0..RUNS {
                let vals: Vec<String> = (0..n).map(|i| if same { format!("v{run}") } else { format!("v{run}-{i}") }).collect();
                let s = Instant::now();
                a(&pool, &ids, &vals).await;
                t[0].push(s.elapsed().as_secs_f64() * 1e3);
                let s = Instant::now();
                b(&pool, &ids, &vals).await;
                t[1].push(s.elapsed().as_secs_f64() * 1e3);
                let s = Instant::now();
                c(&pool, &ids, &vals, same).await;
                t[2].push(s.elapsed().as_secs_f64() * 1e3);
            }
            let [ta, tb, tc] = t.map(median);
            // contrôle : la dernière écriture (C) est bien en base
            let last: String = sqlx::query_scalar("SELECT nom FROM bench_cells WHERE id = ?").bind(ids[n - 1]).fetch_one(&pool).await.unwrap();
            assert_eq!(last, if same { format!("v{}", RUNS - 1) } else { format!("v{}-{}", RUNS - 1, n - 1) });
            println!("{n:>6} {:>9} | {ta:>10.2} {tb:>10.2} {tc:>10.2} | ×{:.1}", if same { "identiques" } else { "distinctes" }, tb / tc);
        }
    }
    sqlx::query("DROP TABLE bench_cells").execute(&pool).await.unwrap();
}
