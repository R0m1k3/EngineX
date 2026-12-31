# EngineX - règles pour les agents

Application locale qui pilote un agent de code : backend Rust (`crates/server`, binaire `enginex`),
UI Svelte 5 (`web/`, embarquée dans le binaire), image Docker basée sur `ghcr.io/ggml-org/llama.cpp:server-cuda`.

## Commandes
- Tests Rust : `cargo build -p enginex-fake-llama && cargo test --workspace` (faux llama-server des tests)
- Lint : `cargo fmt --check` et `cargo clippy --workspace --all-targets -- -D warnings`
- Test de contrat avec le vrai Codex (npm, réseau) : `scripts/contract-codex.sh` (exec, app-server, pont des sessions)
- Fichiers attendus du pont (`tests/contract/appserver-*.jsonl`) : `UPDATE_FIXTURES=1 scripts/contract-codex.sh`, puis relire le diff
- Instantané de la spec des sandboxes : `UPDATE_FIXTURES=1 cargo test -p enginex-sandbox`, puis relire le diff
- Bout en bout Docker (CI, job `sandbox-e2e`) : `ENGINEX_TEST_DOCKER=1 cargo test -p enginex-server --test sandbox_docker -- --ignored`
  (réseau `enginex-sandbox-test`, proxy sur 127.0.0.1:23750 et uid 1000 : voir `.github/workflows/ci.yml`)
- Image devbox : `docker build --build-arg CODEX_VERSION=<version> docker/devbox`
- Fichiers attendus du crate `oai` : `UPDATE_FIXTURES=1 cargo test -p enginex-oai`, puis relire le diff
- Instantanés, Fichiers, vérification : `cargo test -p enginex-server --test snapshots --test files --test verify`
- UI : `cd web && npm ci && npm run check && npm run build`
- Build release (exige `web/dist`) : `cargo build --release -p enginex-server`
- Dev : `cd web && npm run dev` + `ENGINEX_DATA=/tmp/ex ENGINEX_BIND=127.0.0.1:8090 cargo run -p enginex-server`

## Règles
- Aucun secret (clé, jeton, mot de passe) dans les fichiers, les commits ou les logs.
- Toute route `/api` nouvelle passe sous `require_session`, sauf décision explicite.
- Les erreurs de l'API passent par `ApiError` (`{"error":"<code>"}`) ; les corps JSON par `ApiJson`.
  Exception : les routes `/v1/*` (Codex, clients OpenAI) répondent au format OpenAI
  `{"error":{"code","message","type"}}` par `V1Error`, et sont protégées par une clé d'API, pas par la session.
- `serde_json` sans la feature `preserve_order` (la traduction `oai` doit rester déterministe ; contrôlé en CI).
- Opérations sur le moteur : `begin_job` d'abord, porte de service (`serve_gate`) ensuite, jamais l'inverse.
- Moteur gardé pendant une mise à jour (`supervisor::Handoff`) : une version lit ce que la précédente a écrit. Un champ
  ajouté là ou à `LaunchSpec` porte `#[serde(default)]`, sinon le modèle est rechargé.
- Sauvegarde (`backup.rs`) : un fichier de `<data>` qui ne se recrée pas s'ajoute à `PARTS`. L'archive contient la clé du
  coffre : droits 600, jamais servie par l'API.
- Code repris d'un autre projet : le noter dans `NOTICE.md`.
- Sandboxes : la spec du conteneur n'est construite que par `enginex_sandbox::spec::container_spec` (fonction pure,
  instantané testé) ; aucun autre montage, port ou capacité. Le relais Docker (`crates/dockergate`) relit chaque
  création et refuse tout ce qui sort de cette spec : un réglage ajouté à la spec doit l'être aussi à sa liste
  (`policy::HOST_KEYS`, testée sur les mêmes instantanés), et un dossier de plus à `policy::mountable`, sinon les
  sandboxes ne démarrent plus. Il ne transmet que ce qu'il a contrôlé, réécrit (`Policy::check` rend le corps).
  Les dossiers montés passent par `sources::Sources` (ouverts sans suivre de lien) et le conteneur les compare avant
  sa commande (`sources::checked`) : une session peut remplacer le dossier d'une autre par un lien.
- Réseau local des sandboxes : la spec demande la coupure (`Spec.lan`, étiquettes `enginex.lan` et `enginex.lan-allow`),
  le relais la fait (`dockergate::lan`, `netcut`) par un conteneur bref, seul à avoir NET_ADMIN ; la sandbox n'est
  annoncée démarrée qu'ensuite. Une adresse que l'utilisateur donne ailleurs pour ses sessions s'ajoute à `lan::plan`.
- Le relais n'est pas mis à jour avec l'application : EngineX doit marcher avec un relais plus ancien, et dire ce qui
  manque (`lan::relay_cuts`).
- Secrets du coffre : ils ne sortent que par `vault::env_for` (environnement d'une sandbox) et `vault::all_values`
  (masquage). Tout texte venant de Codex passe par le masqueur avant d'être stocké, diffusé ou envoyé au modèle.
- Notifications et requêtes de Codex : seules celles de `enginex_codex::types::WHITELIST` et `SERVER_REQUESTS` sont
  traitées ; une nouvelle méthode s'ajoute là, avec son cas dans le test de contrat.
- Fichiers d'un dossier que la sandbox écrit (topic, copie) : jamais de chemin suivi par le noyau ; passer par
  `files::open_beneath` (openat2 `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`) et ses fonctions (`read_beneath`,
  `create_beneath`, `remove_beneath`).
- Git sur un dossier que la sandbox écrit : uniquement par le conteneur d'aide (`Backend::run_helper`, spec
  `spec::helper_spec`, sans réseau) et des scripts fixes de `snapshots.rs` (macros `prelude!` et `snap_core!`, réglages
  `-c` communs) ; aucune valeur venue de l'utilisateur dans le script, tout passe par l'environnement.
- Retours arrière, annulations et instantanés : prendre le verrou du dossier (`snapshots::lock`) une fois par fonction
  publique ; les fonctions `*_locked` le demandent en argument.
- Mémoire (`<data>/workspace/memory/`) : toute écriture passe par `memory::update` (verrou, masquage, taille,
  versions, `memory_seen`), jamais d'écriture directe.
- Serveur MCP (`mcp.rs`) : une méthode ou un outil nouveau arrive avec son test dans `tests/mcp.rs` ; les arguments
  sont contrôlés par le schéma de l'outil (`validate`).
- Écritures dans `CODEX_HOME` d'une session (monté en écriture dans la sandbox) : seulement par
  `sandboxes::write_private` ou `skills::install_into`, qui ne suivent pas les liens.
- Textes de l'UI et de la doc en français.
