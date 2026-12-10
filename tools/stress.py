#!/usr/bin/env python3
"""Stress test temps réel du CRM : N faux utilisateurs connectés en WebSocket.

Chaque robot : se connecte (cookie), ouvre /ws, envoie son pointeur ~30 fois/s, change de sélection,
verrouille une cellule texte, envoie quelques PATCH dessus, la libère ; un robot ajoute une ligne de temps en temps.
Un robot « chaos » renomme la colonne modifiée et réordonne les colonnes pendant ce temps (--schema-every) ;
comme un navigateur, chaque robot recharge toute la feuille (GET) à chaque événement « schema ».
Mesures : latence PATCH (HTTP), latence de diffusion (valeur horodatée → réception chez les autres),
messages reçus, refus 423, 400 (colonne renommée entre-temps : course attendue), 5xx, rechargements,
cohérence finale (colonnes et lignes), CPU / mémoire du serveur.

Usage :
  tools/stress.py --url http://127.0.0.1:3199 --db sqlite://chemin/copie.db --bin target/release/crm-rust \
                  --pid <pid serveur> --levels 5,20,50 --duration 20
Les comptes stress<i>@test sont créés au besoin par `crm-rust create-user` sur la même base.
À lancer sur une copie de la base : les robots écrivent dans la colonne de test et ajoutent des lignes.
"""
import argparse, asyncio, json, os, random, struct, subprocess, time
from urllib.parse import urlparse

import websockets

PASSWORD = "stress-motdepasse"


async def http(base, method, path, body=None, cookie=None):
    """Requête HTTP/1.1 minimale (stdlib seule) → (statut, en-têtes, corps)."""
    u = urlparse(base)
    reader, writer = await asyncio.open_connection(u.hostname, u.port)
    data = json.dumps(body).encode() if body is not None else b""
    head = f"{method} {path} HTTP/1.1\r\nHost: {u.netloc}\r\nConnection: close\r\nContent-Length: {len(data)}\r\n"
    if body is not None:
        head += "Content-Type: application/json\r\n"
    if cookie:
        head += f"Cookie: {cookie}\r\n"
    writer.write(head.encode() + b"\r\n" + data)
    await writer.drain()
    raw = await reader.read()
    writer.close()
    header, _, payload = raw.partition(b"\r\n\r\n")
    lines = header.decode().split("\r\n")
    headers = [l.split(": ", 1) for l in lines[1:] if ": " in l]
    return int(lines[0].split()[1]), headers, payload


def pct(xs, p):
    if not xs:
        return float("nan")
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(len(xs) * p / 100))]


def proc_sample(pid):
    """(temps CPU en s, mémoire résidente en Mo) du serveur."""
    if not pid:
        return None
    with open(f"/proc/{pid}/stat") as f:
        fields = f.read().rsplit(")", 1)[1].split()
    cpu = (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")
    with open(f"/proc/{pid}/status") as f:
        rss = next(int(l.split()[1]) for l in f if l.startswith("VmRSS")) / 1024
    return cpu, rss


class Stats:
    def __init__(self):
        self.patch_ms, self.bcast_ms = [], []
        self.recv = self.sent = self.locked = self.errors = self.rows_added = 0
        self.bad = self.e5xx = self.schema_ops = 0
        self.reload_ms = []


async def bot(i, args, cookie, ids, col_idx, col_name, stats, stop):
    view = {"idx": col_idx, "name": col_name}  # vue locale, rafraîchie à chaque « schema » comme le navigateur
    ws_url = args.url.replace("http", "ws", 1) + "/ws"
    async with websockets.connect(ws_url, additional_headers={"Cookie": cookie}, max_size=2**20) as ws:
        # page affichée par ce robot (200 lignes) : ses curseurs ne vont qu'aux sessions de la même page
        pg = random.randrange(max(1, (len(ids) + 199) // 200)) if args.pages else 0
        page_ids = ids[pg * 200:(pg + 1) * 200] or ids
        await ws.send(struct.pack("<BH", 11, pg))

        async def receiver():
            async for m in ws:
                stats.recv += 1
                if isinstance(m, str) and '"schema"' in m:
                    asyncio.create_task(reload())
                elif isinstance(m, str) and '"cell"' in m:
                    v = json.loads(m).get("value")
                    if isinstance(v, str) and v.startswith("t"):
                        stats.bcast_ms.append((time.time_ns() - int(v[1:].split("-")[0])) / 1e6)

        async def reload():
            t0 = time.perf_counter()
            st, _, body = await http(args.url, "GET", "/api/leads", None, cookie)
            if st != 200:
                stats.e5xx += st >= 500
                stats.errors += st < 500
                return
            stats.reload_ms.append((time.perf_counter() - t0) * 1000)
            names = [c["name"] for c in json.loads(body)["columns"]]
            name = next((n for n in names if n.startswith(args.col)), None)  # la colonne modifiée a pu être renommée
            if name:
                view["name"], view["idx"] = name, names.index(name)

        async def pointer():
            while not stop.is_set():
                row = random.choice(page_ids)
                await ws.send(struct.pack("<BIHBB", 1, row, random.randrange(10), random.randrange(256), random.randrange(256)))
                stats.sent += 1
                if random.random() < 0.03:  # ~1 sélection/s
                    await ws.send(struct.pack("<BIHIH", 2, row, 0, random.choice(page_ids), 3))
                    stats.sent += 1
                await asyncio.sleep(0.033)

        async def editor():
            await asyncio.sleep(random.random() * 2)
            while not stop.is_set():
                row = random.choice(page_ids)
                await ws.send(struct.pack("<BIH", 5, row, view["idx"]))
                for k in range(3):
                    t0 = time.perf_counter()
                    try:
                        st, _, _ = await http(args.url, "PATCH", f"/api/leads/{row}", {"field": view["name"], "value": f"t{time.time_ns()}-{i}-{k}"}, cookie)
                        stats.patch_ms.append((time.perf_counter() - t0) * 1000)
                        if st == 423:
                            stats.locked += 1
                        elif st == 400:
                            stats.bad += 1  # colonne renommée avant notre rechargement
                        elif st >= 500:
                            stats.e5xx += 1
                        elif st != 200:
                            stats.errors += 1
                    except OSError:
                        stats.errors += 1
                    await asyncio.sleep(0.15)
                await ws.send(b"\x06")
                await asyncio.sleep(1.5 + random.random())

        async def adder():
            while not stop.is_set():
                await asyncio.sleep(args.add_every)
                st, _, _ = await http(args.url, "POST", "/api/leads", None, cookie)
                stats.rows_added += st == 200
                stats.errors += st != 200

        tasks = [asyncio.create_task(t()) for t in (receiver, pointer, editor)] + ([asyncio.create_task(adder())] if i == 0 and args.add_every > 0 else [])
        await stop.wait()
        for t in tasks:
            t.cancel()


async def chaos(args, cookie, stats, stop):
    """Renomme la colonne modifiée (nom ↔ nom_x) et réordonne les colonnes pendant que les autres écrivent."""
    alt = args.col + "_x"
    while not stop.is_set():
        await asyncio.sleep(args.schema_every)
        st, _, body = await http(args.url, "GET", "/api/leads", None, cookie)
        cols = [c["name"] for c in json.loads(body)["columns"] if not c.get("readonly")]
        if random.random() < 0.5:
            cur = args.col if args.col in cols else alt
            st, _, _ = await http(args.url, "PATCH", f"/api/column/{cur}", {"name": alt if cur == args.col else args.col}, cookie)
        else:
            random.shuffle(cols)
            st, _, _ = await http(args.url, "PUT", "/api/columns/order", cols, cookie)
        stats.schema_ops += st in (200, 204)
        stats.e5xx += st >= 500
        stats.errors += st not in (200, 204) and st < 500


async def login(args, i):
    email = f"stress{i}@test"
    st, headers, _ = await http(args.url, "POST", "/api/auth/login", {"email": email, "password": PASSWORD})
    if st == 401:
        env = dict(os.environ, DATABASE_URL=args.db)
        subprocess.run([args.bin, "create-user", email, f"Robot {i}", PASSWORD], env=env, check=True, capture_output=True)
        st, headers, _ = await http(args.url, "POST", "/api/auth/login", {"email": email, "password": PASSWORD})
    if st != 204:
        raise SystemExit(f"connexion {email} : statut {st}")
    return next(v for k, v in headers if k.lower() == "set-cookie").split(";")[0]


async def level(n, args, cookies, ids, col_idx, col_name):
    stats, stop = Stats(), asyncio.Event()
    before = proc_sample(args.pid)
    t0 = time.perf_counter()
    st, _, body = await http(args.url, "GET", "/api/leads", None, cookies[0])
    before_data = json.loads(body)
    bots = [asyncio.create_task(bot(i, args, cookies[i], ids, col_idx, col_name, stats, stop)) for i in range(n)]
    if args.schema_every > 0:
        bots.append(asyncio.create_task(chaos(args, cookies[0], stats, stop)))
    await asyncio.sleep(args.duration)
    stop.set()
    for r in await asyncio.gather(*bots, return_exceptions=True):
        if isinstance(r, Exception):
            print(f"  robot en échec : {type(r).__name__}: {r}")
    dt = time.perf_counter() - t0
    after = proc_sample(args.pid)
    cpu = f"{(after[0] - before[0]) / dt * 100:5.0f}%" if before else "  n/a"
    rss = f"{after[1]:6.1f}" if after else "   n/a"
    print(f"{n:6} | {stats.sent / dt:8.0f} | {stats.recv / dt:9.0f} | {len(stats.patch_ms) / dt:6.0f} | "
          f"{pct(stats.patch_ms, 50):6.1f} {pct(stats.patch_ms, 99):7.1f} | {pct(stats.bcast_ms, 50):6.1f} {pct(stats.bcast_ms, 99):7.1f} | "
          f"{stats.locked:4} {stats.bad:4} {stats.e5xx:4} {stats.errors:4} {stats.rows_added:4} | "
          f"{stats.schema_ops:4} {pct(stats.reload_ms, 50):6.0f} {pct(stats.reload_ms, 99):6.0f} | {cpu} {rss}")
    # cohérence : mêmes colonnes (à l'ordre et au renommage près), aucune ligne perdue ; on remet le nom d'origine
    st, _, body = await http(args.url, "GET", "/api/leads", None, cookies[0])
    after = json.loads(body)
    norm = lambda d: sorted(c["name"].removesuffix("_x") for c in d["columns"])
    ok_cols = norm(after) == norm(before_data)
    ok_rows = len(after["rows"]) == len(before_data["rows"]) + stats.rows_added
    if any(c["name"] == args.col + "_x" for c in after["columns"]):
        await http(args.url, "PATCH", f"/api/column/{args.col}_x", {"name": args.col}, cookies[0])
    print(f"         cohérence : colonnes {'OK' if ok_cols else 'KO'}, lignes {'OK' if ok_rows else 'KO'} "
          f"({len(after['rows'])} = {len(before_data['rows'])} + {stats.rows_added})")


async def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--url", default="http://127.0.0.1:3199")
    ap.add_argument("--db", required=True, help="DATABASE_URL du serveur testé (pour créer les comptes)")
    ap.add_argument("--bin", default="target/release/crm-rust")
    ap.add_argument("--pid", type=int, help="PID du serveur (CPU / mémoire)")
    ap.add_argument("--levels", default="5,20,50,100")
    ap.add_argument("--duration", type=float, default=20)
    ap.add_argument("--add-every", type=float, default=5, help="s entre deux ajouts de ligne (0 = aucun)")
    ap.add_argument("--col", default="nom", help="colonne texte modifiée par les robots")
    ap.add_argument("--pages", type=int, default=1, help="1 = robots répartis sur les pages de 200 lignes, 0 = tous page 1")
    ap.add_argument("--schema-every", type=float, default=3, help="s entre deux renommages/réordonnancements (0 = aucun)")
    args = ap.parse_args()
    levels = [int(x) for x in args.levels.split(",")]

    cookies = [await login(args, i) for i in range(max(levels))]
    st, _, body = await http(args.url, "GET", "/api/leads", None, cookies[0])
    data = json.loads(body)
    ids = [r["id"] for r in data["rows"]]
    names = [c["name"] for c in data["columns"]]
    col_idx = names.index(args.col)
    print(f"{len(ids)} lignes, {len(names)} colonnes, {args.duration:.0f} s par palier\n")
    print("robots | envois/s |  reçus/s | PATCH/s | PATCH ms p50   p99 | diffusion ms p50  p99 |  423  400  5xx  err +lig | schéma  GET p50  p99 |   CPU  RSS Mo")
    for n in levels:
        await level(n, args, cookies, ids, col_idx, args.col)


asyncio.run(main())
