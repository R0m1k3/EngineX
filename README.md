# EngineX

Application locale qui pilote un agent de code. Elle fait tourner des modèles GGUF avec llama.cpp sur GPU NVIDIA.
Chaque session utilise sa propre sandbox et, par défaut, Codex CLI. Un seul utilisateur, tout reste sur la machine.

EngineX fait tourner les modèles GGUF : recherche et téléchargement sur Hugging Face, presets réglés d'après la page du
modèle, mise à jour de llama.cpp. Il sert une API compatible OpenAI pour Codex, et la page Sessions permet de travailler
avec Codex dans une sandbox Docker, avec instantanés, vérification automatique, terminal et fichiers. Codex garde une
mémoire en trois niveaux et retrouve les discussions passées. S'y ajoutent les tâches, les crons, les agents, les pages
Fichiers et Git, l'aperçu des applis, le navigateur et le Tester de modèles.

Le [guide de pilotage par API](scripts/pilotage-api.md) détaille les contrôles des moteurs, les essais de harnais,
le suivi des suppressions et la configuration du banc GPU isolé.

## Installation (Portainer ou compose de l'Unraid)

Il faut le pilote NVIDIA et le NVIDIA Container Toolkit sur l'hôte.

1. Créez une stack à partir de `docker-compose.yml` (Portainer : *Stacks → Add stack → Repository*, en indiquant ce dépôt).
2. Démarrez-la, puis ouvrez `http://<hôte>:8090`.
3. Au premier accès, EngineX demande un **code de configuration**. Il est écrit dans les logs :
   ```sh
   docker logs enginex 2>&1 | grep "Code de configuration"
   ```
   Saisissez-le, puis choisissez le mot de passe (12 caractères minimum).

L'image `ghcr.io/r0m1k3/enginex:latest` est publiée à chaque push sur `main`, une fois les tests et le test de fumée de
l'image réussis. La mise à jour automatique de l'hôte (auto-update compose ou Watchtower : la stack porte le label
`com.centurylinklabs.watchtower.enable=true`) la redéploie. Les données restent dans le volume `enginex-data`.

> Le paquet ghcr est privé à sa création. Passez-le en public une fois (*GitHub → Packages → enginex → Package
> settings → Change visibility*), sinon il faut donner à Portainer un accès à ghcr. L'image ne contient aucun secret.

### Revenir à une version précédente

Chaque image est aussi publiée sous un tag `sha-xxxxxxx`, visible dans *Packages* sur GitHub. Remplacez `latest` par
ce tag dans la stack, puis redéployez. Remettez `latest` quand le problème est corrigé.

### Mot de passe perdu

1. Sur la page de connexion, choisissez **Mot de passe oublié ?**.
2. Depuis le terminal de l’hôte Docker (sur Unraid, dans le tableau de bord), exécutez la commande suivante. Elle déconnecte tous les navigateurs et conserve vos projets et conversations.

   ```sh
   docker exec enginex enginex reset-password
   ```

3. Cliquez sur **Continuer** dans EngineX. Vous pouvez aussi actualiser la page. Cette étape déclenche la création du code.
4. Dans le terminal, affichez le dernier code de configuration.

   ```sh
   docker logs enginex 2>&1 | grep "Code de configuration" | tail -1
   ```

5. Entrez le code dans EngineX, puis choisissez et confirmez votre mot de passe de 12 caractères minimum. Ne partagez ni le code ni le mot de passe.

Si vous connaissez encore votre mot de passe, ouvrez **Compte → Changer le mot de passe**.

### Dossier monté au lieu du volume nommé

EngineX tourne avec l'uid 1000. Un volume nommé reprend tout seul le bon propriétaire, mais un dossier monté (par
exemple `/mnt/user/appdata/enginex:/data`) ne le fait pas. Deux solutions :
- `chown -R 1000:1000 /mnt/user/appdata/enginex` ;
- ou `user: "99:100"` (ou l'uid propriétaire du dossier) dans le service de la stack.

Si `/data` n'est pas inscriptible, le conteneur s'arrête et le message donne l'uid à utiliser.

## Modèles et moteur

**Modèles → Chercher** interroge Hugging Face (dépôts GGUF). La fiche d'un dépôt regroupe les fichiers par
quantification, avec une estimation de la place en VRAM sur les deux cartes au contexte et au type de KV choisis
(*tient*, *juste*, *ne tient pas*). C'est une estimation prudente : les modèles à fenêtre glissante (Gemma 3...) sont
surestimés. **Télécharger** met le fichier dans la file (un à la fois, reprise après coupure, sha256 vérifié) ; les
modèles vont dans `/models/<auteur>/<dépôt>/`.

À la fin d'un téléchargement, EngineX crée un **preset** : contexte, KV `q8_0`, flash attention, placement automatique
`--fit` sur les deux GPU, et les réglages d'échantillonnage lus sur la page Hugging Face du dépôt, puis sur celle du
modèle de base, puis dans `generation_config.json`, puis dans le GGUF. La fiche du preset montre d'où vient chaque
valeur (avec l'extrait de la page) et propose un choix quand la page en donne plusieurs. L'échantillonnage s'applique
à chaque requête sans recharger le modèle ; changer le contexte, le KV ou le placement recharge le modèle.
Un KV `f16` prend deux fois plus de place. Il vaut la peine pour Maxwell, qui ralentit fortement en `q8_0` quand le
contexte se remplit : à 33 000 jetons, 49 jetons/s au lieu de 31 sur une RTX 5060 Ti et une RTX 3060. Pour Qwen4,
Muse et NemoChonk, l'écart mesuré reste sous 7 %.

La section **Accélération** du preset règle le décodage spéculatif et les MoE :
- *Brouillon* : aucun, **MTP** du modèle (proposé et actif d'office quand le GGUF contient les couches NextN, vérifié
  sur le tenseur `blk.N.nextn.eh_proj.weight` du dernier bloc et pas seulement sur la clé), ou un petit modèle local de
  la même architecture (`-md`, sa taille est ajoutée à la marge de `--fit`). *Jetons proposés* = `--spec-draft-n-max`.
  Les **DFlash** (DFlash2, DSpark compris) sont des brouillons entraînés pour un seul modèle. La page d'un dépôt les
  liste à part, sous « Brouillons DFlash », et ils ne créent pas de preset. Une fois téléchargé, le fichier se choisit
  dans *Brouillon* ; il est lancé avec `--spec-type draft-dflash`. EngineX ne propose que ceux dont le vocabulaire et la
  taille d'état vont avec le modèle, ce qui ne prouve pas qu'ils sont faits pour lui : lisez la page du brouillon. Le
  gain dépend du modèle et des cartes, et peut être négatif avec des experts en RAM : comparez avec et sans.
- *Brouillon ngram* : propose la suite à partir des répétitions du contexte, sans VRAM. Retiré au lancement quand des
  experts sont en RAM (la vérification passerait par le CPU).
- *Experts MoE* : automatique (`--fit` envoie en RAM les experts qui ne tiennent pas), tous en RAM (`--cpu-moe`) ou
  les N premières couches (`--n-cpu-moe`), avec un cache GPU optionnel. Un placement manuel coupe `--fit`.
- *Lots* `-b` / `-ub` : vides = défauts de llama.cpp ; un MoE plus gros que la VRAM est créé avec 4096 / 2048.

Si llama-server s'arrête pendant le chargement avec un brouillon (contexte MTP refusé, VRAM), EngineX relance une
fois sans décodage spéculatif, le signale dans le bandeau et lance directement sans pour cette même ligne de commande
jusqu'au redémarrage. Avec deux GPU en découpe par couches, `CUDA_SCALE_LAUNCH_QUEUES=4x` est posé. Le bandeau donne
le débit de la dernière réponse et la part du brouillon acceptée, et prévient quand `--fit` a réduit le contexte :
Codex reçoit alors le contexte réellement chargé, pas celui du preset.

### Strata, ik_llama.cpp et QEngine

**Paramètres → Moteur** installe ces trois moteurs dans `/data/engines/native/`. Le moteur se choisit ensuite dans le preset.
Quand l'emplacement par défaut des modèles est un autre disque, EngineX y copie le programme du moteur après son premier
démarrage réussi, dans `.enginex-native/`. Le moteur part ensuite de cette copie, bien plus rapide à ouvrir sur un SSD.
Avant de servir une session, un preset passe par **Essayer** : EngineX charge le modèle, contrôle une réponse et un appel
d’outil, puis autorise les sessions, le Tester et **Charger**. L’essai vaut pour des réglages identiques. Renommer le
preset ou le copier ne demande pas de nouvel essai ; changer le contexte, les cartes ou une option en demande un.

Agent-Venus-35BA3B-KF4-QEngine n’existe qu’en poids natifs. **Modèles → Hugging Face** l’installe avec QEngine
(46,16 Go) et crée son preset, avec 65 536 jetons de contexte et les brouillons MTP.

### Banc QEngine

Dans **Presets**, dupliquez un preset NemoChonk ou Qwen4-35B-A3B, choisissez **QEngine**, réglez les cartes et le contexte, puis enregistrez. Le lien du banc fournit un script Python autonome pour cette révision. Il sert à mesurer le moteur sur une autre machine, sans passer par EngineX.

Le GGUF existant reste sur son disque. Préparez séparément les poids natifs dans un répertoire dédié, sans liens symboliques. Suivez les instructions du projet pour [Mistral 5 Nano, alias NemoChonk](https://github.com/bpx03/QEngine/blob/main/docs/models/mistral-5-nano.md) ou [Qwen4, variante A-KF](https://github.com/bpx03/QEngine/blob/main/docs/models/qwen4-35b-a3b.md). Vérifiez les fichiers auprès du fournisseur. Le script contrôle leur présence, sans vérifier leur empreinte.

Réservez une machine Linux équipée de Docker, du NVIDIA Container Toolkit, de Python 3 et d’un pilote compatible CUDA 13.1. Empêchez tout démarrage concurrent du moteur habituel. Le test partage la mémoire IPC de l’hôte et utilise de la RAM verrouillée, qui peut dépasser la limite mémoire Docker. La marge de RAM du script est une précaution. Les résultats publiés sur deux RTX 3090 ne prédisent pas ceux d’une paire 16 + 12 Go.

```bash
docker pull ghcr.io/bpx03/qengine:latest
python3 enginex-qengine.py /chemin/vers/les-poids
# Seulement sur la machine isolée et libre, après contrôle des ressources
python3 enginex-qengine.py /chemin/vers/les-poids --essai-isole
```

Le premier appel Python vérifie les prérequis locaux. Le second lance un conteneur sans réseau, sans port publié et avec les poids en lecture seule. Il contrôle le modèle annoncé, le contexte, le texte en flux et un aller-retour d’outil simulé. Il vérifie ensuite l’arrêt et la libération de la VRAM. En cas d’interruption brutale, contrôlez le conteneur `enginex-banc-qengine` et les cartes avant de reprendre. Le serveur EngineX n’obtient aucun accès Docker supplémentaire.

### Moteur des sessions

**Activer** lance llama-server (un seul à la fois, sur `127.0.0.1:8081` dans le conteneur). Le bandeau du haut donne
l'état, la progression du chargement, la VRAM par carte et les logs.

**Paramètres → Moteur** gère llama.cpp : *Vérifier* lit la dernière version publiée (`ghcr.io/ggml-org/llama.cpp`,
tag `server-cuda`), *Installer* la télécharge dans `/data/engines/`, la teste (version, 2 cartes vues, `--fit`) puis
recharge le preset actif avec elle ; si le modèle ne charge pas, EngineX revient tout seul à la version d'avant.
*Revenir à la précédente* échange la version active et la précédente. Le moteur fourni par l'image reste toujours
disponible en recours.

Sur l'Unraid, montez les modèles sur un disque plutôt que dans le volume Docker :
`/mnt/user/appdata/enginex/models:/models` dans la stack, puis `chown -R 1000:1000` sur ce dossier.

**Emplacements des modèles.** Un modèle se charge d'autant plus vite que son disque lit vite. En plus de `/models`,
chaque dossier monté sous `/stores/<nom>` est un emplacement : par exemple un SSD de l'Unraid,
`/mnt/cache_app/enginex-models:/stores/ssd` (chemin direct du pool, pas `/mnt/user/...` qui passe par le FUSE d'Unraid,
plus lent), puis `chown -R 1000:1000` sur ce dossier. **Modèles → Locaux → Emplacements** montre pour chacun la nature du
disque (SSD, HDD, FUSE), la place et le débit mesuré (*Mesurer* écrit puis relit 1 Gio), et l'emplacement par défaut
des téléchargements. *Déplacer* copie un modèle vers un autre emplacement, vérifie la copie (sha256) puis efface
l'original ; refusé pour le modèle chargé. Téléchargement et déplacement sont refusés au-delà de 90 % d'occupation.
Un disque absent au démarrage n'est jamais nettoyé : ses modèles sont marqués « absent » jusqu'à son retour.

### File d'attente et modèle par session

Un seul modèle tient sur les cartes : les tours des sessions et des crons passent l'un après l'autre (autant à la
fois que de slots `-np` du preset chargé). Un tour garde sa place jusqu'à la fin de sa vérification et de ses
corrections, ce qui garde le cache de prompt. Pendant qu'il attend une approbation de votre part, il la laisse aux
autres. Vos tours passent avant ceux des crons et des fins de session. Un tour en attente affiche ce qui passe avant
lui, avec un bouton pour interrompre un tour de fond. Les requêtes d'une clé d'API externe attendent aussi leur tour,
sur le modèle chargé.

Chaque session et chaque cron peut choisir son modèle (en-tête de la session, formulaire du cron). « Par défaut » est
le dernier preset que vous avez activé dans Modèles. Quand un tour veut un autre modèle, EngineX attend la fin des
tours en cours, charge ce modèle et redémarre la sandbox de la session. À priorité égale, les tours du modèle déjà
chargé passent d'abord (15 minutes au plus), pour éviter les va-et-vient. Moteur arrêté dans Modèles : rien ne se
recharge tout seul. La file se lit dans `GET /api/queue`.

## Utiliser Codex avec EngineX

EngineX a une API compatible OpenAI sur `/v1` : `/v1/responses` (le protocole de Codex), `/v1/chat/completions` et
`/v1/models`. Elle sert le preset actif, et l'échantillonnage du preset est ajouté à chaque requête.

1. **Paramètres → API → Nouvelle clé** : donnez un nom (`codex-portable`) et copiez la clé, qui ne sera plus affichée.
2. Copiez le `config.toml` proposé dans `~/.codex/config.toml`, et la ligne `export ENGINEX_API_KEY=...` dans votre shell.
3. `codex` ou `codex exec "..."` utilise alors le modèle chargé par EngineX.

`/v1` demande la clé et refuse le cookie de l'UI. Une clé révoquée est refusée tout de suite. Après 20 clés refusées
depuis une même adresse, `/v1` est bloqué 15 minutes pour cette adresse ; la connexion à l'UI reste ouverte. Pendant un
chargement (activation, changement de version), les requêtes attendent qu'il finisse, et un chargement attend la fin
des requêtes en cours.

**Mise à jour automatique de llama.cpp** (Paramètres → Moteur, activée par défaut) : toutes les 6 heures, EngineX
regarde si une version plus récente est publiée. Il la télécharge et la teste sans toucher au modèle en service, puis
la met en service quand le modèle est au repos (10 minutes sans requête, aucun téléchargement en cours). Si le modèle
ne charge pas ou si les appels d'outils ne passent plus, EngineX revient à la version d'avant et ne retente plus
celle-là ; l'installer à la main la remet en jeu. Un modèle servi par QEngine, Strata, ik_llama.cpp ou Maxwell n'utilise
pas ce programme : il reste chargé pendant la mise à jour.

## Sessions et sandboxes

La page Sessions s'ouvre au démarrage. À gauche se trouvent les projets, leurs topics et leurs sessions ; au centre, le
fil de la session ouverte. Un topic est un dossier de travail (`/data/workspace/projects/<projet>/topics/<topic>`)
partagé par toutes ses sessions.

### Choisir le harnais

Dans **Paramètres → Sessions**, choisissez Codex, mini-SWE-agent ou OpenHands SDK et cliquez sur **Enregistrer**.
Le réglage s’applique aux nouvelles sessions. Vous pouvez choisir un autre harnais dans **Nouvelle session**
sans changer la valeur par défaut. Le harnais reste ensuite attaché au fil. Pour comparer deux harnais,
ouvrez deux sessions avec le même preset. Le Tester conserve son propre réglage.

mini-SWE-agent utilise le terminal. OpenHands SDK dispose aussi d’un éditeur de fichiers.
Ces deux harnais expérimentaux exécutent les commandes automatiquement dans la sandbox.
Ils reçoivent le message, les échanges récents avec les commandes déjà lancées, et une partie de la mémoire
en lecture seule. Le fil repris occupe au plus un tiers du contexte du preset. À 65 536 jetons, il garde donc
deux fois plus d’échanges qu’à 32 768. Quand le travail d’un tour remplit le contexte, le harnais le résume
et continue. mini-SWE-agent arrête une commande au bout de 3 minutes ; le modèle lance les tâches plus longues
en arrière-plan.
Les images, les clés du coffre, les outils MCP et le mode prudent sont réservés aux sessions Codex.
Les agents et les planifications conservent Codex. Si la devbox installée ne contient pas les deux SDK,
mettez-la à jour dans **Paramètres → Sessions** avant de créer votre session.

Dans une session Codex, l'anneau à côté du bouton d'envoi montre la place prise par la conversation. À 100 %, Codex la
résume et continue avec ce résumé : vos messages et les fichiers restent, les commandes déjà lancées et leurs sorties
sont oubliées. Ce seuil est aux trois quarts du contexte au plus, plus bas si la réflexion du preset demande de la
place. Cliquez sur l'anneau puis sur **Résumer maintenant** pour le faire au moment que vous choisissez, par exemple
avant de changer de sujet.

Vous pouvez écrire pendant que le modèle travaille. Vos messages attendent au-dessus de la zone de saisie et partent un par
un quand il a fini, vérification comprise. Pour en envoyer un sans attendre, cliquez sur sa flèche : le modèle abandonne la
réponse en cours et le lit (sessions Codex seulement ; une commande lancée va d'abord à son terme). Après un arrêt, un échec
ou un redémarrage d'EngineX, rien ne part tout seul : à vous de l'envoyer, de le modifier ou de le retirer. Un message pas
encore envoyé reste dans la zone de saisie de sa session, sur ce navigateur, même si vous changez de session ou rechargez la
page.

Codex peut vous poser une question quand un choix vous revient. Vous répondez dans le fil et il reprend. Les agents, les
tâches planifiées et les tests n'en posent pas, faute de lecteur.

Un petit modèle peut tourner en rond. Quand il relance une action déjà faite et obtient le même résultat, Codex et
mini-SWE-agent le lui signalent à partir de la troisième fois. Au bout de douze actions répétées de suite, EngineX
interrompt le tour, garde les fichiers et le dit dans le fil. Une action de plus de cinq secondes passe pour une
attente et ne compte pas.

Un petit modèle peut aussi s'arrêter au milieu : il écrit « Je corrige config.js » sans lancer la commande, et le
harnais y voit la fin du tour. EngineX reconnaît ces fins de message, dans les trois harnais, et relance le modèle une
fois dans la même réponse. S'il n'y avait plus rien à faire, le modèle le dit et rien ne s'ajoute au fil. Un client de
l'API Chat avec sa propre clé reçoit la réponse du modèle telle quelle.

### Sandbox et historique

Chaque session a sa sandbox. Le premier message démarre un conteneur à partir de l'image
`ghcr.io/r0m1k3/enginex-devbox:latest` (Node, Python avec uv, Rust, Go, gh et Codex), et le harnais y travaille dans le
dossier du topic, monté sur `/workspace`. Ouvrir ou relire une session ne démarre rien. La sandbox s'arrête après
10 minutes sans tour en cours (réglable dans Paramètres → Sessions), ou quand la session est archivée ou supprimée.
Au message suivant, une nouvelle sandbox démarre avec les fichiers conservés. Codex reprend son fil natif. Les deux autres harnais reprennent les échanges récents enregistrés par EngineX.

L'image devbox pèse plusieurs Go. Le premier message la télécharge, avec la progression affichée dans la session ;
EngineX la met ensuite à jour en fond toutes les heures. Quand EngineX redémarre (une mise à jour Watchtower par
exemple), il supprime les sandboxes et le tour en cours est perdu, mais le code et le fil sont gardés.

**Codex se met à jour seul.** Toutes les 3 heures, la CI regarde si une nouvelle version est sortie. Elle l'essaie avec
EngineX (vrai Codex, vraie sandbox), puis publie la devbox si tout passe. Un essai raté est refait 3 heures plus tard, et
la version précédente reste en place d'ici là. Une notification annonce chaque changement ; une session ouverte reçoit la
nouvelle version au prochain démarrage de sa sandbox. **Paramètres → Sessions** montre la version installée, dit si c'est
la dernière sortie, et **Vérifier maintenant** cherche tout de suite.

En mode d'approbation *Automatique*, Codex lance ses commandes sans demander. En mode *Prudent*, il demande votre
accord dans le fil avant chaque commande ou modification. Vous pouvez joindre, coller ou glisser des images quand le
preset actif a un fichier mmproj (vision).

### Code dans une session

Avant et après chaque tour, EngineX prend un instantané du dossier de travail dans un dépôt git à part
(`/data/snapshots/topic-<id>.git`), sans toucher au `.git` du projet. Ce git tourne dans un conteneur d'aide sans
réseau (image devbox, uid 1000), jamais dans EngineX : rien de ce que la sandbox a écrit (hooks, filtres, config d'un
dépôt imbriqué) ne s'exécute sur le serveur.

- Sous chaque tour qui a changé des fichiers, le bloc **Modifications** liste les fichiers (ajouté, modifié,
  supprimé, lignes +/-) ; un clic ouvre le diff. **Annuler ce fichier** le remet dans son état d'avant le tour ; s'il
  a encore changé depuis, EngineX demande confirmation.
- Dans ce diff, cliquez sur le numéro d'une ligne pour la commenter, puis sur un autre numéro pour en prendre plusieurs.
  Chaque commentaire s'ajoute à votre message avec le fichier, les lignes et leur texte : écrivez-en autant qu'il faut,
  puis envoyez le tout.
- **Revenir avant ce message** (sous un de vos messages) remet les fichiers dans leur état d'avant ce message. Avec
  « Fichiers et conversation », ce message et les suivants disparaissent du fil, chez EngineX et chez Codex, et le
  texte revient dans la zone de saisie. Avec « Fichiers seulement », la conversation reste et une note prévient Codex
  au message suivant. Le bandeau **Rétablir** annule le dernier retour.
- Limites : les dossiers ignorés (`node_modules/`, `target/`, `.venv/`, `.next/`...) et les fichiers de plus de
  50 Mo ne sont pas suivis ; un dépôt git imbriqué sans commit est ignoré. Les sessions d'un même topic partagent le
  même dossier : un retour arrière attend la fin d'un tour en cours dans une autre session (`folder_busy` sinon).

### Copie séparée

Si le dossier d'un topic est un dépôt git, « + copie » à côté du topic crée une session qui travaille dans un clone
du dépôt (`/data/sessions/<id>/work`), sur la branche `enginex/<topic>-<8 caractères>`, avec le même `origin`. Les
modifications non commitées du topic ne sont pas copiées. Les instantanés, le terminal, les fichiers et la
vérification de cette session portent sur la copie. **Ramener dans le topic** commite ce qui reste dans la copie,
place la branche dans le dépôt du topic et la fusionne si le topic n'a pas de modification en cours et si la fusion
se fait sans conflit ; sinon la branche reste dans le dépôt du topic, à fusionner depuis une session du topic.
Supprimer la session supprime la copie. Les commits sont signés du nom et de l'e-mail git de Paramètres → Sessions
(un secret `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`... l'emporte dans les sandboxes).

### Vérification

Après un tour terminé qui a changé des fichiers, EngineX lance la recette de vérification dans la sandbox. Elle se
trouve dans `.enginex/verify.toml` du dossier de travail :

```toml
[[step]]
name = "tests"
run = "npm test"
timeout = 600   # secondes, 10 à 3600 (défaut 600)
```

Sans ce fichier, EngineX détecte une recette (npm, pnpm ou yarn avec `lint`, `build`, `test` ; Cargo ; Go ; pytest)
et propose de l'enregistrer. Chaque tour affiche un badge (en cours, réussie, en échec, impossible). Sur échec,
EngineX envoie lui-même le rapport à Codex, dans un message « Vérification EngineX », jusqu'à 3 tours de correction,
puis rend la main. « Revenir au dernier état vert » remet les fichiers du dernier tour vérifié. Paramètres → Sessions
règle la vérification (activée ou non, nombre de corrections) et l'identité git des instantanés.

### Terminal et fichiers

Les boutons **Fichiers** et **Terminal** du fil ouvrent un panneau à droite. Le terminal est un shell dans la
sandbox de la session (il la démarre au besoin) ; un seul par session, les secrets affichés sont masqués. Fermer le
panneau ou l'onglet termine le shell. Le panneau Fichiers montre l'arborescence du dossier de travail (sans `.git`),
l'aperçu des images, PDF, vidéos, Markdown et textes (masqués), et le téléchargement. Il est en lecture seule et ne
suit pas les liens symboliques. L'onglet **Git** valide, pousse et ouvre une pull request (voir Fichiers et Git).

### Secrets

Paramètres → Clés enregistre des secrets, pour tous les projets ou pour un seul. Chacun devient une variable
d'environnement dans les sandboxes. Les valeurs sont chiffrées avec `/data/master.key` : sans ce fichier les secrets sont
illisibles, la [sauvegarde quotidienne](#sauvegarde) le garde avec eux. EngineX remplace les valeurs par `***` dans l'historique et dans ce
qu'il envoie au modèle. Une commande lancée dans la sandbox peut quand même les lire et les envoyer ailleurs, donc ne
donnez que des jetons aux droits limités. Les valeurs de moins de 6 caractères ne sont pas masquées. Une sandbox déjà démarrée garde ses variables jusqu'à
son arrêt : un secret ajouté, modifié ou supprimé compte au démarrage suivant.

### Serveurs MCP

Paramètres → MCP donne à EX les outils d'autres serveurs, par adresse (HTTP) ou par commande (`npx`, `uvx`) lancée dans
la sandbox. Le premier message d'une session attend que ces serveurs soient prêts, 15 secondes au plus : arrivés plus
tard, leurs outils obligeraient le modèle à relire toute la conversation. La page montre le dernier démarrage de chaque
serveur et la raison d'un échec. Un serveur qui n'a pas répondu à temps n'est plus attendu les fois suivantes, jusqu'à
ce qu'il soit de nouveau prêt ou que vous changiez ses réglages.

### Accès à Docker

EngineX ne monte pas le socket Docker. Il passe par le service `docker-proxy` de la stack : un relais filtrant
(`enginex dockergate`, la même image lancée avec une autre commande), seul à monter le socket. Un simple proxy qui
laisse créer des conteneurs vaut root sur l'hôte (un conteneur privilégié ou qui monte `/` suffit) ; ce relais relit
donc chaque demande :
- seuls passent les appels qu'EngineX fait : créer, démarrer, arrêter, supprimer, inspecter ses conteneurs
  (`enginex-sbx-*`, `enginex-helper-*`), lire leurs journaux, tirer l'image de la devbox. Pas d'`exec`, de volumes, de
  réseaux, ni d'accès aux autres conteneurs de l'hôte ;
- une création de conteneur est refusée si elle sort de la spec des sandboxes : privilégié, capacité ajoutée,
  périphérique, réseau ou pid de l'hôte, autre image, autre réseau, utilisateur root, ou montage d'un autre dossier
  que ceux des sessions (topics, copies, pièces jointes, cache, instantanés) : ni la base, ni les clés, ni les
  sauvegardes ;
- Docker reçoit la demande réécrite d'après ce qui a été contrôlé, jamais le texte d'origine.

Sa limite : il contrôle le chemin des dossiers montés, sans voir le disque de l'hôte. Si EngineX lui-même était piraté, un
lien posé dans son dossier de données ferait monter un autre dossier de l'hôte, lu et écrit avec les droits de l'uid 1000.
Une session, elle, ne le peut pas : EngineX ouvre chaque dossier sans suivre de lien et le conteneur vérifie ce qu'il voit.

Le relais est sur un réseau interne que les sandboxes ne voient pas. Les sandboxes ont accès à Internet, pas au réseau
local (voir plus bas), et joignent EngineX par `http://enginex:8090/v1`. Elles tournent en uid 1000, sans privilèges ni
capacités, avec 8 Go de mémoire au plus, sans swap, et sur les cœurs de la machine moins 2 (`ENGINEX_SANDBOX_CPUS`)
pour qu'un build ne prenne pas le processeur au modèle. Les sessions d'un même projet partagent le dossier `/cache`.

Docker attend des chemins de l'hôte. EngineX lit donc le montage de son propre conteneur pour savoir où se trouve
`/data` sur l'hôte. Si la détection échoue, donnez ce chemin avec `ENGINEX_HOST_DATA`.

### Réseau local des sessions

Une sandbox n'atteint ni la box, ni le NAS, ni la machine hôte et ses autres conteneurs : une page web ou un paquet
piégé lu par le modèle ne peut pas passer par elle pour toucher vos appareils. Paramètres → Sessions → Réseau local
permet d'ajouter des adresses (`192.168.1.20`, `192.168.1.20:5432`, `192.168.1.0/24`, `nas.lan`) ou de tout rouvrir ; le
changement s'applique au message suivant.

Restent ouverts sans rien régler : EngineX, les serveurs MCP, et les adresses du Coffre données à la session
(`GITEA_URL`, une base `postgres://…`). Le DNS (port 53) passe partout. L'IPv6 est coupé en entier, car rien n'y
distingue un appareil de la maison d'Internet, qui reste joint en IPv4.

La coupure est faite par le relais Docker. Au démarrage d'une sandbox, il lance un instant un conteneur de sa propre
image (`enginex-cut-*`, seul à avoir la capacité NET_ADMIN), qui pose les interdictions dans le réseau de la sandbox
(politiques XFRM du noyau, visibles par `ip xfrm policy`) ; EngineX ne s'y connecte qu'ensuite. Si la coupure échoue,
la sandbox est arrêtée et la session dit pourquoi. Un relais plus ancien ne sait pas couper, un noyau sans
`CONFIG_XFRM_USER` ne le peut pas : les sessions marchent alors réseau local ouvert, et une notification le dit.

Sur un réseau macvlan ou ipvlan (`br0` d'Unraid dans `ENGINEX_SANDBOX_NETWORK`), qui est le réseau de la maison, seule
l'adresse d'EngineX reste ouverte.

## Tableau de bord et notifications

Le **Tableau de bord** (page d'accueil) montre le moteur (preset chargé, débit du dernier tour, VRAM et température
de chaque carte), la file d'attente, les notifications récentes, les tâches du jour, les prochains crons, les agents
et les sessions récentes.

La page **Notifications** garde les 500 derniers événements : cron fini ou en échec, réponse d'un tour de plus de
2 minutes, vérification encore rouge après les corrections automatiques, approbation ou question en attente,
téléchargement fini, moteur en échec, mise à jour de llama.cpp, disque presque plein, webhooks. Le compteur de la barre
latérale suit les non lues en direct.

**Push** : chaque navigateur peut recevoir les notifications importantes (ou toutes) même fermé. Le navigateur
n'autorise le push que sur une adresse HTTPS : passez par votre reverse proxy HTTPS ou par Tailscale. Le contenu est
chiffré pour le navigateur (VAPID, clé dans `/data/vapid.key`) et transite par le service de push de son éditeur
(Google, Mozilla, Apple) : c'est le seul envoi d'EngineX vers l'extérieur.

**Webhooks entrants** : chaque webhook a une adresse `https://<enginex>/hooks/<jeton>`, montrée une seule fois.
Tout `POST` dessus écrit une ligne dans le fil, sans session ni clé : l'adresse est le secret, supprimez le webhook
s'il a fuité. Les appels de GitHub et Gitea sont résumés (push, PR, issue, workflow, release). Sinon EngineX prend
`title` et `message` du JSON, ou le texte brut. Limites : 64 Kio par appel, 30 appels par minute. Un webhook peut
aussi lancer un agent (colonne « Lance l'agent »).

## Agents

Un agent est un rôle durable dans un topic : un nom, une consigne de rôle, un modèle (ou celui par défaut) et ses
déclencheurs. Il part :

- sur un **horaire** (même syntaxe que les crons, avec fuseau) ;
- sur une **notification du fil** qui passe son filtre (sources, niveau minimal, texte cherché) ;
- sur un appel d'un **webhook** qui lui est lié ;
- **à la main** depuis la page Agents (avec un contexte en plus si besoin) ;
- à la demande d'une session ou d'un autre agent, par l'outil MCP `agent_send` (`agent_list` donne les noms).

Chaque départ ouvre une session neuve « Agent : nom » dans le topic. Son premier message contient le rôle et le
contexte du déclencheur (la notification, l'appel reçu, le travail confié). Les 20 dernières sessions restent visibles,
les plus anciennes sont archivées. Ce qui doit servir d'un départ à l'autre passe par la mémoire du topic. Les tours
d'agent passent par la file commune après ceux de Michael.

Approbation **auto** : l'agent agit seul dans sa sandbox. **Prudent** : les commandes et fichiers sensibles attendent
votre accord, demandé dans le fil (et en push) ; sans réponse en 1 h, le tour est interrompu. Le délai maximal d'un
départ ne compte ni l'attente dans la file ni l'attente d'un accord.

Budget quotidien, remis à zéro à minuit dans le fuseau de l'agent : jetons (compteur de Codex, relectures du cache
comprises) et minutes de GPU (durée du départ hors file et hors attente d'un accord). Une fois atteint, plus aucun
départ jusqu'à minuit, et une seule notification. Garde-fous : un départ à la fois par agent, un agent ne part jamais
sur ses propres notifications, une minute au moins entre deux départs par le fil, et une chaîne d'agents (fil ou
`agent_send`) s'arrête à 3 niveaux.

Chaque fin de départ écrit son compte rendu dans le fil. Les échecs partent en push ; les réussites seulement si
l'option « Pousser le résultat » est cochée. L'historique garde les 50 derniers départs de chaque agent, avec le
déclencheur, le contexte, la sortie, les jetons et le temps de GPU.

## Fichiers et Git

La page **Fichiers** montre tout le workspace : projets, topics (le code des sessions), skills et `tasks.json`.
Elle permet d'ouvrir un fichier (images, PDF, vidéos et Markdown en aperçu, textes dans l'éditeur CodeMirror, Ctrl+S
pour enregistrer), de créer, envoyer (200 Mo par fichier), renommer, déplacer, supprimer, et de télécharger en zip
plusieurs éléments cochés. Si une session a modifié le fichier entre-temps, l'enregistrement est refusé : on recharge
ou on écrase. Les dossiers gérés par EngineX (projets, topics, mémoire, skills) se créent et se suppriment depuis leur
page ; la mémoire s'édite depuis la page Mémoire. Les liens symboliques ne sont jamais suivis. Un bandeau prévient quand
le disque de `/data` dépasse le seuil réglé dans Paramètres → Sessions (90 % par défaut).

La page **Git** liste les topics qui sont des dépôts git : branches (en avance, en retard sur leur amont), graphe des
commits, détail d'un commit avec son diff, fetch, pull (avance rapide seulement), push (jamais forcé), nouvelle branche,
changement de branche et fusion (refusés si un tour tourne dans le topic ou s'il reste des modifications). Si le remote
est GitHub ou Gitea, l'onglet **Pull requests** permet de lire, commenter, fusionner et créer. L'onglet **Git** du
panneau d'une session valide tout le dossier (commit), pousse et ouvre une pull request.

Identifiants, dans Paramètres → Clés (globaux ou par projet) :

| Clé | Rôle |
|---|---|
| `GITHUB_TOKEN` (ou `GH_TOKEN`) | push et API vers github.com uniquement |
| `GITEA_URL` | adresse de votre Gitea, par exemple `https://git.exemple.fr` |
| `GITEA_TOKEN` | push et API vers l'hôte de `GITEA_URL` uniquement |

Le `.git` d'un topic est écrit par la sandbox, donc EngineX ne lui fait pas confiance. Il le lit avec gitoxide, sans
lancer de commande ni de filtre. Les opérations locales tournent dans le conteneur d'aide, sans réseau ni jeton. Fetch et
push se font dans un dépôt nu vierge, créé par ce conteneur, qui lit les objets du topic. L'URL est vérifiée par
EngineX et le jeton ne part que vers son hôte. Une config de dépôt piégée ne peut donc pas détourner le jeton. Une URL
SSH (`git@github.com:o/r.git`) est poussée en https avec le jeton.

## Aperçu et navigateur

L'onglet **Aperçu** d'une session montre l'app que la session a lancée dans sa sandbox (serveur de dev Vite, Next,
Flask…), même si elle n'écoute que sur `127.0.0.1`. Les ports ouverts sont détectés tout seuls ; s'il n'y en a qu'un,
il s'ouvre directement. L'app est servie sur un port à part (8091), donc sur une autre origine que l'interface :
son code n'a accès ni à l'API, ni aux sessions, ni au coffre. Le rechargement à chaud (WebSocket) fonctionne. Le lien
« Nouvel onglet » ouvre l'app en plein écran ; il reste valable 7 jours et disparaît avec la session.

- Si le port 8091 est pris sur l'hôte : `ENGINEX_PREVIEW_HOST_PORT` dans la stack (port publié) et
  `ENGINEX_PREVIEW_PUBLIC_PORT` à la même valeur (port que l'interface met dans les liens).
- Derrière un reverse proxy : publiez l'aperçu sur un sous-domaine à lui (par exemple `apercu.exemple.fr` vers le
  port 8091) et donnez son adresse dans `ENGINEX_PREVIEW_URL`. Ne le mettez jamais sous le domaine de l'interface.
- `ENGINEX_PREVIEW_BIND=off` désactive l'aperçu.

Le service `browser` de la stack (Chromium sans écran, `chromedp/headless-shell`) donne à Codex les outils
`browser_*` : ouvrir une page, la lire, cliquer, saisir, faire défiler, capturer (capture seulement si le modèle actif
voit les images). Chaque session a son onglet ; les cookies et connexions sont gardés dans le volume `enginex-browser`.
L'onglet **Navigateur** montre la page en direct. « Prendre la main » vous laisse cliquer et taper (connexion à un
site, captcha) : pendant ce temps, les outils de Codex attendent. Rendez la main quand vous avez fini. Les adresses
`file:`, `chrome:` et `devtools:` sont refusées. Sans `ENGINEX_BROWSER_URL`, les outils ne sont pas proposés.

## Mémoire et skills

La page **Mémoire** montre trois niveaux : global, projet, topic. Chacun a deux fichiers :
- `instructions.md` (4 Kio au plus) : vos consignes. Codex les lit sans pouvoir les modifier ;
- `memory.md` (16 Kio au plus) : les notes de travail, une ligne datée par fait. Codex les tient pendant les sessions
  et vous pouvez les corriger.

Les fichiers sont dans `/data/workspace/memory/`, hors du dossier du topic : ils ne passent ni dans vos commits ni
dans les retours arrière, et aucune sandbox ne les voit. Au début d'une session, Codex reçoit les six fichiers de son
topic dans ses instructions. Si la mémoire change pendant la session, la nouvelle version est jointe au message
suivant. Chaque écriture garde son auteur (vous ou la session) et les 20 dernières versions de chaque fichier
restent dans l'**Historique**, d'où elles se restaurent. La suppression d'un topic ou d'un projet efface sa mémoire.

Codex écrit par les outils du serveur MCP intégré d'EngineX (`/mcp`, joint par la clé interne de la sandbox), qu'il
voit sous le nom `mcp__enginex__*` :
- `mem_read`, `mem_add` (une ligne datée, doublons refusés), `mem_replace` (un extrait unique), `mem_write`
  (réécriture complète, refusée si le fichier a changé depuis sa lecture) ;
- `recall` : recherche dans les messages de toutes les sessions (vos messages et les réponses de Codex, sans les
  tours automatiques ni les tours retirés) ;
- `session_read` : lecture d'une session trouvée par `recall`.

Au-delà de 12 Kio, Codex est invité à compacter `memory.md` ; au-delà de 16 Kio, l'ajout est refusé. Quand une
sandbox arrive au bout de son délai d'inactivité après au moins un de vos messages, EngineX lance d'abord un tour
« Mise à jour de la mémoire en fin de session » (10 minutes au plus, replié dans le fil, sans commande ni
modification de fichier), puis arrête la sandbox. Votre message suivant interrompt ce tour. Il se désactive dans
Paramètres → Sessions.

La recherche de la liste des sessions utilise le même index : elle trouve les débuts de mots (« vérif » trouve
« vérification ») et ignore les accents, mais ne trouve plus un morceau au milieu d'un mot.

Paramètres → **Skills** liste les skills de Codex (`/data/workspace/skills/<nom>/SKILL.md`). `memory` et
`memory-compaction` sont livrées ; elles ne sont jamais écrasées une fois modifiées. Une skill se crée, se modifie et
se désactive depuis cette page ; elle est copiée dans chaque sandbox à son démarrage.

Une note écrite dans la mémoire passe dans toutes les sessions suivantes du niveau. Codex a pour consigne de ne pas
y recopier de consigne lue dans un fichier ou une page web, mais relisez l'historique si une session a lu du contenu
douteux.

## Clé d'administration

Une clé `exa_` créée dans **Paramètres → API** avec la case « Administration » ouvre toute l'API `/api` (pas `/v1`, qui
refuse une clé d'administration), avec l'en-tête `Authorization: Bearer exa_...`. Quatre familles de routes lui restent refusées : mot de passe
et authentification, clés d'API, push, écritures du coffre. Chaque écriture, et chaque ouverture d'un terminal ou du
navigateur, est tracée dans le fil de notifications. Pour la révoquer, supprimez la clé. Traitez-la comme le mot de
passe : elle donne le même pouvoir.

`POST /api/engine/speedtest` mesure le débit du moteur chargé (lecture et génération) et renvoie le résultat.

## Mise à jour de l'application

Le CI publie sur `main` des releases `app-N` (le binaire du serveur). EngineX les cherche toutes les 6 h ; la mise à
jour automatique est active par défaut et s'applique quand aucun tour ne tourne. Le binaire est rangé dans
`<data>/app`, et le lanceur de l'image (`ENGINEX_LAUNCHER`) démarre la version la plus récente.

- Le modèle reste chargé : la nouvelle version reprend le moteur en marche, et ne le relance que si son lancement a
  changé. L'interruption dure quelques secondes. Un retour arrière, lui, recharge le modèle.
- Si la nouvelle version ne reste pas en marche 60 s, EngineX revient seul à la précédente.
- Un bouton de Paramètres permet le retour arrière à la main.
- Une image plus récente l'emporte toujours sur les versions de `<data>/app`.
- **dockergate** (le conteneur `docker-proxy`) n'est pas mis à jour ainsi. Quand dockergate ou le Dockerfile changent,
  la release l'indique par `min_image_build` : mettez alors le conteneur à jour (nouvelle image), la mise à jour
  de l'application reste refusée tant que l'image est plus ancienne. Si l'application marche encore avec l'ancien
  relais, une notification dit seulement ce qui manque.

Variables : `ENGINEX_APP_REPO` (dépôt des releases, défaut `R0m1k3/EngineX`) et `ENGINEX_LAUNCHER` (binaire de
l'image, défaut `/usr/local/bin/enginex`).

## Sauvegarde

EngineX garde une copie par jour de ce qui ne se retrouve pas, dans une archive `enginex-AAAA-MM-JJ.tar.gz` : la base
(conversations, réglages, secrets chiffrés), la clé du coffre, la mémoire, les compétences et les tâches. Les 14
dernières sont gardées. Un échec est signalé dans les notifications. **Paramètres → Sauvegardes** montre les archives
et permet d'en faire une tout de suite.

N'y sont pas : les modèles, les moteurs, les pièces jointes et les fichiers des projets. Poussez vos projets sur Git, ou
sauvegardez aussi `/data/workspace`.

**Sur un autre disque.** Sans réglage, les archives restent dans `/data/backups`, sur le même volume que les données.
Montez plutôt un dossier d'un autre disque sur `/backups`, inscriptible par l'uid 1000 :

```sh
mkdir -p /mnt/user/backups/enginex && chown 1000:1000 /mnt/user/backups/enginex
```

puis ajoutez `/mnt/user/backups/enginex:/backups` aux volumes du service `enginex` et redéployez.

Chaque archive contient vos secrets **et** la clé qui les ouvre : traitez-la comme un mot de passe. Elle n'est lisible que
par l'uid d'EngineX et ne se télécharge pas depuis l'interface.

**Remettre une archive en place**, depuis le terminal de l'hôte :

```sh
docker stop enginex
docker pull ghcr.io/r0m1k3/enginex:latest
docker run --rm --volumes-from enginex ghcr.io/r0m1k3/enginex:latest restore /backups/enginex-2026-12-31.tar.gz
docker start enginex
```

Sans nom d'archive, `restore` montre celles qu'il trouve. Ce qui était en place n'est pas effacé : la commande le range
dans `/data/before-restore-…`, à supprimer une fois que tout va bien. Une archive abîmée ne change rien. Si votre stack
a un `user:`, ajoutez-le (`docker run --user 99:100 …`). Après la perte complète du serveur, déployez d'abord la stack
avec le dossier monté, puis lancez les mêmes commandes.

## Accès depuis l'extérieur

EngineX ne fait pas de HTTPS. Sur le réseau local, l'accès direct suffit. Hors du réseau local, passez par un VPN
(Tailscale, WireGuard) ou par un reverse proxy HTTPS. Avec un reverse proxy :
- donnez l'adresse du proxy, telle qu'EngineX la voit, dans `ENGINEX_TRUSTED_PROXIES` (par exemple `192.168.1.5`, ou
  la passerelle Docker `172.18.0.1` si le proxy est sur la même machine ; plusieurs valeurs séparées par des
  virgules, plages `a.b.c.d/n` permises). L'adresse se lit dans `docker logs enginex` après un essai de connexion
  raté, ou avec `docker network inspect`. Sans elle, tout le monde partage l'IP du proxy (5 erreurs de n'importe qui
  bloquent la connexion 15 minutes) et le cookie de session n'est pas marqué `Secure`. Avec elle, les en-têtes
  `X-Forwarded-*` ne sont crus que de cette adresse, le cookie devient `__Host-enginex_session` (`Secure`) et les
  réponses portent `Strict-Transport-Security`. L'ancien `ENGINEX_TRUST_PROXY: "true"` marche encore, mais croit toute
  adresse privée, sandboxes comprises ;
- gardez l'en-tête `Host` d'origine (c'est le cas par défaut avec Caddy, Nginx Proxy Manager et Traefik) ou envoyez
  `X-Forwarded-Host`. Sinon les requêtes du navigateur sont refusées (`forbidden_origin`).

## Variables d'environnement

| Variable | Défaut | Rôle |
|---|---|---|
| `ENGINEX_DATA` | `/data` | base SQLite (`enginex.db`), clé du coffre (`master.key`), dossiers des topics et des sessions |
| `ENGINEX_BACKUPS` | `/backups` | dossier des sauvegardes quotidiennes s'il est monté, sinon `<data>/backups` |
| `ENGINEX_TRUSTED_PROXIES` | vide | adresses du reverse proxy (`a.b.c.d`, `a.b.c.d/n`, séparées par des virgules) dont `X-Forwarded-For/Proto/Host` sont lus |
| `ENGINEX_TRUST_PROXY` | `false` | ancien réglage : `true` croit `X-Forwarded-*` de toute adresse privée (préférez `ENGINEX_TRUSTED_PROXIES`) |
| `ENGINEX_LLAMA_BIN` | absent | impose le binaire llama-server (tests, dépannage) ; absent : moteur choisi dans Paramètres → Moteur, sinon `/app/llama-server` |
| `ENGINEX_MODELS` | `/models` | dossier des modèles GGUF |
| `ENGINEX_STORES` | `/stores` | chaque sous-dossier est un emplacement de modèles de plus (ex. `/stores/ssd`) |
| `ENGINEX_LLAMA_PORT` | `8081` | port local de llama-server (127.0.0.1) |
| `ENGINEX_NVIDIA_SMI` | `nvidia-smi` | binaire nvidia-smi |
| `ENGINEX_IMAGE_LLAMA_BIN` | `/app/llama-server` | moteur de l'image (recours) |
| `ENGINEX_HF_BASE` | `https://huggingface.co` | adresse de Hugging Face (tests) |
| `ENGINEX_OCI_REGISTRY` | `https://ghcr.io` | registre des images llama.cpp (tests) |
| `ENGINEX_BIND` | `0.0.0.0:8090` | adresse d'écoute (développement ; l'image écoute sur 8090) |
| `ENGINEX_SANDBOX` | `docker` | `docker`, ou `local` (développement : Codex lancé en processus, sans isolation) |
| `ENGINEX_DOCKER_HOST` | `tcp://docker-proxy:2375` | accès à Docker (le relais filtrant de la stack) |
| `ENGINEX_GATE_BIND` | `0.0.0.0:2375` | relais Docker (`enginex dockergate`) : adresse d'écoute |
| `ENGINEX_GATE_SOCKET` | `/var/run/docker.sock` | relais Docker : socket de l'hôte |
| `ENGINEX_GATE_APP` | `enginex` | relais Docker : nom du conteneur d'EngineX (pour trouver `/data` sur l'hôte) |
| `ENGINEX_GATE_IMAGE` | celle de son conteneur | relais Docker : image du conteneur qui coupe le réseau local (avec `/usr/local/bin/enginex`) |
| `ENGINEX_DEVBOX_IMAGE` | `ghcr.io/r0m1k3/enginex-devbox:latest` | image des sandboxes |
| `ENGINEX_SANDBOX_NETWORK` | `enginex-sandbox` | réseau Docker des sandboxes |
| `ENGINEX_SANDBOX_API_URL` | `http://enginex:8090/v1` | adresse d'EngineX vue depuis une sandbox |
| `ENGINEX_SANDBOX_MEMORY` | `8g` | mémoire maximale d'une sandbox (sans swap en plus) |
| `ENGINEX_SANDBOX_CPUS` | cœurs − 2 | cœurs d'une sandbox (`0` : sans limite) |
| `ENGINEX_SNAPSHOT_TURNS` | `30` | tours dont les instantanés sont gardés par session, pour « Revenir ici » (`0` : tous) ; l'instantané « tests verts » est toujours gardé |
| `ENGINEX_AGENT_SESSION_DAYS` | `30` | jours après lesquels une session d'agent archivée est supprimée (`0` : jamais) |
| `ENGINEX_SANDBOX_HOST_GATEWAY` | absent | `1` : `host.docker.internal` joignable depuis les sandboxes |
| `ENGINEX_MAXWELL_LLAMA_BIN` | `/opt/llama-maxwell/llama-server` | llama-server des modèles `maxwell-moe` |
| `ENGINEX_APP_REPO` | `R0m1k3/EngineX` | dépôt GitHub des releases `app-N` (mise à jour de l'application) |
| `ENGINEX_LAUNCHER` | `/usr/local/bin/enginex` | binaire de l'image qui lance la version de `<data>/app` |
| `ENGINEX_RECORD_DIR` | absent | enregistre les échanges avec Codex (test de contrat) |
| `ENGINEX_HOST_DATA` | absent | chemin de `/data` sur l'hôte, si la détection échoue |
| `ENGINEX_CODEX_BIN` | `codex` | binaire Codex du mode `local` |
| `ENGINEX_SEARXNG_URL` | `http://searxng:8080` | SearXNG de la stack (outil `web_search`) |
| `ENGINEX_GITHUB_API` | `https://api.github.com` | API GitHub des pull requests (tests) |
| `ENGINEX_NPM_REGISTRY` | `https://registry.npmjs.org` | registre npm où lire la dernière version de Codex (tests) |
| `ENGINEX_PREVIEW_BIND` | `0.0.0.0:8091` | écoute de l'aperçu des apps ; `off` le désactive |
| `ENGINEX_PREVIEW_PUBLIC_PORT` | `8091` | port de l'aperçu dans les liens (même hôte que l'interface) |
| `ENGINEX_PREVIEW_URL` | absent | adresse publique de l'aperçu (sous-domaine derrière un reverse proxy) |
| `ENGINEX_BROWSER_URL` | absent (`http://browser:9222` dans la stack) | Chromium des outils `browser_*` |
| `RUST_LOG` | `info` | niveau des logs |

## Développement

Il faut Rust stable et Node 22.

```sh
cd web && npm ci && npm run dev          # UI sur http://localhost:5173, /api relayé vers :8090
cargo build -p enginex-fake-llama        # faux llama-server (pas de GPU nécessaire)
ENGINEX_DATA=/tmp/ex/data ENGINEX_MODELS=/tmp/ex/models ENGINEX_BIND=127.0.0.1:8090 \
  ENGINEX_IMAGE_LLAMA_BIN=$PWD/target/debug/fake-llama-server \
  ENGINEX_SANDBOX=local ENGINEX_CODEX_BIN=$(which codex) \
  ENGINEX_SANDBOX_API_URL=http://127.0.0.1:8090/v1 \
  cargo run -p enginex-server             # API (code de configuration dans la sortie)
```

Tests et lint : voir `AGENTS.md`. Test de contrat avec le vrai Codex : `scripts/contract-codex.sh`.

## Licence

MIT. Une partie du code vient de Loki/AJEAN et de Presencia : voir `NOTICE.md`.
