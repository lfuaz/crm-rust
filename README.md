# crm-rust

Un petit CRM collaboratif façon tableur : une grille éditable comme Excel, en temps réel à plusieurs, pilotable par un agent IA via MCP.

Un seul binaire Rust (axum + sqlx) qui embarque le front (HTML/JS vanilla, sans build). SQLite par défaut, MySQL par fichier de configuration.

## Fonctionnalités

- **Grille éditable** : saisie directe, copier/coller TSV compatible Excel et Sheets, Ctrl+Z / Ctrl+Y, tri, recherche, pagination (fluide avec plus de 70 000 lignes).
- **Colonnes à la volée** : texte, entier, décimal, oui/non, date (défaut relatif `today+7d`), liste de choix, lecture seule. On peut les renommer, les réordonner par glisser-déposer ou les supprimer.
- **Mise en forme conditionnelle** : la première règle qui correspond colore la ligne.
- **Temps réel** : curseurs et sélections des autres, verrou de cellule pendant l'édition, bulle de chat au curseur (Alt+Entrée), détection d'absence.
- **Insight** : graphes de création des lignes, plus des graphes personnalisés ajoutés par un agent.
- **API REST et serveur MCP** authentifiés par jeton (menu profil → *API & MCP*).
- **Sécurité** : mots de passe argon2, sessions et jetons stockés hachés, cookie HttpOnly, contrôle d'origine (CSRF), en-têtes CSP, anti force brute.

## Démarrer

```sh
cargo build --release
./target/release/crm-rust    # http://0.0.0.0:3100, base SQLite crm.db dans le dossier courant
```

Le binaire est autonome : le front est compilé dedans, il suffit de le copier sur un serveur. En debug (`cargo run`), le front est relu depuis `static/` à chaque requête : on modifie le HTML sans recompiler.

Le premier compte se crée librement sur la page de connexion. Ensuite, l'inscription est fermée, sauf avec `ALLOW_SIGNUP=1`. Pour créer un compte en ligne de commande :

```sh
cargo run --release -- create-user <email> <nom> <mot de passe>
```

### Configuration

Sans fichier de configuration, le binaire utilise SQLite. Pour MySQL ou d'autres réglages, crée un `crm.conf` à côté (modèle : [`crm.conf.example`](crm.conf.example)), ou passe `--config <fichier>` :

```ini
DATABASE_URL=mysql://crm:motdepasse@127.0.0.1:3306/crm
BIND=0.0.0.0:3100
```

`crm-rust --help` affiche l'aide complète du fichier de configuration. Les mêmes clés marchent en variables d'environnement, qui l'emportent sur le fichier. Une clé inconnue arrête le démarrage avec un message.

| Clé | Défaut | Rôle |
|---|---|---|
| `DATABASE_URL` | `sqlite://crm.db?mode=rwc` | `mysql://user:mdp@hôte:3306/base` pour MySQL |
| `BIND` | `0.0.0.0:3100` | adresse d'écoute |
| `ALLOW_SIGNUP` | — | `1` : inscription ouverte à tous |
| `COOKIE_SECURE` | — | `1` derrière HTTPS |
| `LOCK_TTL_SECS` | `120` | expiration d'un verrou de cellule inactif |

Les tables sont créées et migrées au démarrage.

### Passer de SQLite à MySQL

```sh
python3 tools/sqlite_to_mysql.py crm.db | mysql -u root -p crm   # recrée les tables puis copie tout
echo 'DATABASE_URL=mysql://crm:…@127.0.0.1:3306/crm' > crm.conf
./target/release/crm-rust
```

## Agents : MCP et API

Crée un jeton dans *profil → API & MCP* (il n'est affiché qu'une fois), puis :

```sh
claude mcp add --transport http crm http://localhost:3100/mcp --header "Authorization: Bearer crm_…"
```

Outils MCP : `list_leads`, `create_lead`, `update_lead`, `delete_lead`, `add_column`, `edit_column`, `reorder_columns`, `save_rules`, `list_charts`, `add_chart`, `delete_chart`.

Les écritures d'un agent passent par les mêmes validations et verrous que l'interface, et s'affichent en direct chez tout le monde.

Exemple d'`add_chart` :

```json
{ "title": "CA par mois", "type": "line", "group_by": "created_at",
  "period": "month", "metric": "sum", "value": "chiffre_affaire" }
```

Chaque opération est aussi disponible en REST : `POST /api/op/<nom>` (liste : `GET /api/ops`). L'API REST de l'interface accepte le même jeton dans `Authorization: Bearer …`.

| Route | |
|---|---|
| `GET /api/leads` | colonnes, lignes et règles |
| `POST /api/leads` · `DELETE /api/leads/{id}` | créer / supprimer une ligne |
| `PATCH /api/leads/{id}` | `{ "field", "value" }` |
| `PATCH /api/leads/batch` | `[{ "id", "field", "value" }, …]` : une transaction, un `UPDATE` par colonne |
| `POST /api/columns` · `PATCH`/`DELETE /api/column/{nom}` · `PUT /api/columns/order` | schéma |
| `PUT /api/rules` | mise en forme conditionnelle |
| `GET /ws` | temps réel (protocole décrit en tête de `src/presence.rs`) |

## Organisation

```
src/main.rs        serveur, routes, schéma dynamique, lignes, colonnes, règles
src/auth.rs        comptes, sessions, jetons API
src/presence.rs    WebSocket : curseurs, sélections, verrous, chat (trames binaires)
src/ops.rs         registre des opérations (source unique pour MCP et /api/op)
src/mcp.rs         serveur MCP (JSON-RPC sur HTTP)
src/web.rs         front embarqué dans le binaire (relu sur disque en debug)
src/config.rs      fichier crm.conf
static/            pages : index (grille), insight, api, login ; app.css/app.js communs
static/vendor/     Chart.js (MIT), servi localement
tools/stress.py    test de charge temps réel (robots WebSocket)
tools/sqlite_to_mysql.py   migration SQLite → MySQL
examples/bench_batch.rs    banc d'essai des stratégies d'écriture groupée
```

## Tests

```sh
cargo test
cargo run --release --example bench_batch   # avec DATABASE_URL vers une base jetable
```

## Licence

MIT
