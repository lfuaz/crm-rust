#!/usr/bin/env python3
"""Exporte crm.db (SQLite) en SQL MySQL sur la sortie standard : schéma traduit + données.

    python3 tools/sqlite_to_mysql.py crm.db | docker exec -i mysql sh -c 'mysql -uroot -p"$MYSQL_ROOT_PASSWORD" crm'

Recrée les tables (DROP puis CREATE) : à lancer sur une base MySQL vide ou jetable.
"""
import re
import sqlite3
import sys


def ddl(sql: str) -> str:
    sql = sql.replace("INTEGER PRIMARY KEY AUTOINCREMENT", "BIGINT PRIMARY KEY AUTO_INCREMENT")
    sql = sql.replace("CREATE TABLE IF NOT EXISTS", "CREATE TABLE")
    sql = re.sub(r'"([^"]+)"', r"`\1`", sql)  # identifiants SQLite "x" → MySQL `x`
    sql = re.sub(r"\bINTEGER\b", "BIGINT", sql)  # le code lit tous les entiers en i64
    return sql + " ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci"


def lit(v) -> str:
    if v is None:
        return "NULL"
    if isinstance(v, (int, float)):
        return repr(v)
    s = str(v).replace("\\", "\\\\").replace("'", "\\'").replace("\n", "\\n").replace("\r", "\\r").replace("\0", "\\0")
    return f"'{s}'"


def main(path: str) -> None:
    db = sqlite3.connect(path)
    out = sys.stdout
    out.write("SET NAMES utf8mb4;\nSET FOREIGN_KEY_CHECKS=0;\n")
    tables = db.execute("SELECT name, sql FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'").fetchall()
    for name, sql in tables:
        out.write(f"DROP TABLE IF EXISTS `{name}`;\n{ddl(sql)};\n")
        cur = db.execute(f'SELECT * FROM "{name}"')
        cols = ", ".join(f"`{d[0]}`" for d in cur.description)
        while batch := cur.fetchmany(1000):
            values = ",\n".join("(" + ", ".join(lit(v) for v in row) + ")" for row in batch)
            out.write(f"INSERT INTO `{name}` ({cols}) VALUES\n{values};\n")
    out.write("SET FOREIGN_KEY_CHECKS=1;\n")


if __name__ == "__main__":
    # self-check de l'échappement et de la traduction
    assert lit("l'a\\b") == "'l\\'a\\\\b'" and lit(None) == "NULL" and lit(3) == "3"
    assert ddl('CREATE TABLE IF NOT EXISTS "t" (id INTEGER PRIMARY KEY AUTOINCREMENT, `x` INTEGER)').startswith(
        "CREATE TABLE `t` (id BIGINT PRIMARY KEY AUTO_INCREMENT, `x` BIGINT)")
    main(sys.argv[1] if len(sys.argv) > 1 else "crm.db")
