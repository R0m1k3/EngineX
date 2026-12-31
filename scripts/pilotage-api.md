# Piloter EngineX par API

Les routes ci-dessous nécessitent une session authentifiée ou une clé d’administration transmise par en-tête Bearer sur HTTPS. Injectez la clé depuis le coffre. Gardez les journaux HTTP sans en-têtes. Envoyez les corps en JSON.

## Contrôler le moteur en service

1. Lisez `GET /api/engines`. Vous obtenez le preset chargé, celui par défaut, les versions, les harnais et les cinq moteurs. `installed` indique la présence du fichier local. Si seul un banc externe peut le fournir, ce champ vaut `null`. Chaque profil du banc déclare son propre état.
2. Envoyez `POST /api/engines/llama.cpp/check` avec `{}`, ou avec `{"tag":"server-cuda-b13741"}` si cette version est déjà installée. Pour Maxwell, envoyez `{}` à `POST /api/engines/maxwell/check`. Vérifiez `ok`, `build`, `gpus` et `expected_gpus`. Ce contrôle du binaire préserve le modèle en service. Maxwell demande un modèle d’architecture `maxwell-moe`.
3. Pour télécharger la dernière version de llama.cpp sans changer immédiatement de binaire, envoyez `{"activate":false}` à `POST /api/engine/versions/install`. Sans ce champ, l’installation lance aussi la bascule. Suivez `job` sur `GET /api/engine/versions` jusqu’à `finished` puis vérifiez `error`. Pour basculer explicitement au repos, utilisez `POST /api/engine/versions/{tag}/use`.

## Rechercher par moteur sur Hugging Face

Dans Modèles → Hugging Face, sélectionnez un moteur ou collez le lien du dépôt. Le filtre accepte aussi une recherche sans nom. Les résultats des moteurs externes dépendent des étiquettes publiées par les auteurs. Une étiquette ne garantit pas que le modèle fonctionnera sur vos cartes.

- `GET /api/hf/search?engine=qengine&q=Agent-Venus` accepte aussi `llama.cpp`, `maxwell`, `strata`, `ik_llama.cpp` et `all`. Sans le paramètre `engine`, fournissez un nom pour la recherche GGUF habituelle ou le dépôt d’Agent-Venus.
- `GET /api/hf/libraries` renvoie les bibliothèques et formats déclarés par Hugging Face. Pour filtrer sur une étiquette, utilisez par exemple `GET /api/hf/search?engine=hf:vllm`.
- Le champ `kind` distingue les GGUF (`gguf`), les poids natifs d’Agent-Venus (`venus`), les profils QEngine associés à un GGUF (`profile`) et les fiches à consulter sur Hugging Face (`external`).

### Agent-Venus avec QEngine

Le dépôt [Stableapy/Agent-Venus-35BA3B-KF4-QEngine](https://huggingface.co/Stableapy/Agent-Venus-35BA3B-KF4-QEngine) contient 46,16 Go de fichiers. Le programme QEngine nécessite 866 Mo supplémentaires. Choisissez « Installer avec QEngine » ou envoyez à `POST /api/downloads` le corps suivant. Ajoutez `store` si vous souhaitez choisir le disque.

```json
{"repo":"Stableapy/Agent-Venus-35BA3B-KF4-QEngine","quant":"KF4"}
```

EngineX vérifie la taille et la somme SHA-256 de chaque fichier de la révision `2b637f6e`. Suivez le téléchargement dans `GET /api/downloads`. Le champ `held` vaut vrai quand un modèle se charge depuis le même disque : le téléchargement laisse la place puis reprend seul au même octet. Le preset créé utilise QEngine avec un contexte de 32 768 jetons. Le modèle actif et le modèle par défaut restent inchangés. Pour contrôler le programme, envoyez `{"tag":"agent-venus-kf4"}` à `POST /api/engines/qengine/check`. Lancez ensuite « Essayer » au repos pour valider la génération de texte et un appel d’outil avant la première session. La vision est désactivée pour ce profil.

## Installer un moteur local

Dans Paramètres, ouvrez Moteur puis Installer. Par API, envoyez `POST /api/engines/{nom}/install`. Utilisez `{}` pour `ik_llama.cpp` et `strata`. Pour `qengine`, confirmez avec `{"weights":true}`. Les poids natifs de NemoChonk occupent 63,3 Go sur le stockage principal des modèles. Les deux autres moteurs lisent le GGUF existant. Strata attend un NemoChonk GSQ-RCO.

Avec ik_llama.cpp et NemoChonk, le gabarit accepte uniquement `low`, `high` et `max`. EngineX utilise `low` si vous demandez de couper la réflexion, y compris pour un compactage. Le modèle peut donc encore produire une réflexion courte. Cette conversion ne modifie aucun réglage enregistré.

Avec QEngine, la réflexion choisie dans la session devient le niveau du modèle :

| Session | NemoChonk | Qwen3.8-27B | Agent-Venus |
|---|---|---|---|
| Réflexion courte | `low` | `low` | `low` |
| Réflexion normale | `high` | `medium` | `high` |
| Réflexion longue | `max` | `xhigh` | `xhigh` |

EngineX n’ajoute aucune limite de longueur. « Sans réflexion » la coupe avec Qwen3.8-27B et Agent-Venus. NemoChonk ne sait pas la couper et reste à `low`. Un client de l’API qui envoie `reasoning_effort` suit la même table ; `xhigh`, `max` et `ultra` y valent « longue ».

QEngine écrit ce niveau avant la conversation : en changer en cours de route la fait relire une fois en entier. Les résumés et le tour de mémoire gardent donc le niveau de la session. La réflexion d’un résumé s’arrête après 64 jetons.

Pour Qwen3.8-27B, utilisez `POST /api/engines/qengine/install` avec `{"weights":true,"model":"qwen38-27b"}`. Ce profil télécharge séparément 19,5 Go de poids INT4 et 836 Mo de programme. Aucun téléchargement de NemoChonk n’est nécessaire. Dupliquez un preset de Qwen3.8-27B du dépôt GGUF officiel ou Unsloth. Vérifiez le programme avec `POST /api/engines/qengine/check` et `{"tag":"qwen38-27b"}`. Le champ `qengine_weights` de l’inventaire indique les profils installés. L’export du banc externe reste réservé à NemoChonk et Qwen4.

Suivez `job` sur `GET /api/engine/versions`. Le téléchargement vérifie le SHA-256 de chaque fichier du catalogue intégré. Relancer la même installation reprend les poids interrompus. Le modèle chargé reste en service. Le contrôle `POST /api/engines/{nom}/check` avec `{}` vérifie le démarrage du programme. Il ne prouve pas qu’un modèle tient en mémoire.

Dupliquez le preset, choisissez le moteur puis enregistrez. Quand `trial_ready` vaut vrai, lancez `POST /api/presets/{id}/try` au repos. Les GPU sont réservés et le modèle précédent est déchargé pendant la vérification. Vérifiez le retour du modèle initial et les champs `status`, `result.text_ok` et `result.tools_ok` dans `GET /api/engine/trials`. Avec `{"keep":true}`, un essai réussi laisse le nouveau preset en service au lieu de recharger l’ancien. Le preset par défaut ne change pas. En cas d’échec, l’ancien revient comme d’habitude. L’essai échoue aussi quand le moteur sert un contexte plus court que celui demandé. Seul un essai terminé avec les deux contrôles réussis autorise les sessions pour cette révision et cette version du moteur. Toute modification du preset impose un nouvel essai. Ces trois pilotes servent une conversation à la fois, sans vision. Pour QEngine, le contexte est dans `driver_options.qengine.ctx`. `driver_options.qengine.mtp` à vrai utilise la tête MTP du modèle pour proposer plusieurs jetons à la fois. Comparez la vitesse avec et sans avant de garder ce réglage. L’essai la mesure sur 128 jetons dans `result.prompt_per_second` et `result.predicted_per_second`, avec les brouillons proposés et acceptés dans `result.draft_n` et `result.draft_n_accepted`. `driver_options.qengine.margin_mib` fixe la mémoire laissée libre sur chaque carte, de 256 à 4 096 Mio. Sans ce champ, QEngine choisit. QEngine garde aussi le début des conversations en mémoire vive, 3 Gio pour NemoChonk et 6 Gio pour les profils Qwen, pour ne pas relire tout le contexte à chaque appel.

## Modèle et harnais

- `GET /api/presets` donne les identifiants, les réglages, le moteur, le harnais du Tester et la révision. Pour modifier un preset, envoyez par `PUT /api/presets/{id}` ses champs `name`, `settings`, `engine`, `driver_options`, `bench_harness` et la révision lue. En cas de conflit, relisez le preset.
- `POST /api/presets/{id}/fit` avec les réglages dans `settings` estime la mémoire de llama.cpp et Maxwell. Au repos, `POST /api/presets/{id}/try` avec `{}` mesure le modèle et tente de restaurer celui de départ. Avec `{"keep":true}`, il garde le nouveau si l’essai réussit. Vérifiez `GET /api/engine/trials` et `GET /api/engine`. Les actions `/load` et `/default` sont indépendantes.
- Pour régler les prochains fils, lisez `GET /api/settings/sessions`, modifiez `harness` et renvoyez les réglages par PUT. Un fil existant conserve son harnais. Un nouveau fil accepte aussi `harness` sur `POST /api/sessions`. Les valeurs sont `codex`, `mini-swe-agent` et `openhands`. Les deux SDK expérimentaux nécessitent le mode automatique.
- Pour comparer les trois harnais, lancez à tour de rôle `POST /api/bench/runs` avec par exemple `{"preset_id":9,"harness":"codex","cases":["bugfix"],"skills":false}`. Suivez `GET /api/bench/runs/{id}` et contrôlez le verdict de chaque exercice. Pour arrêter la série, utilisez `POST /api/bench/runs/{id}/stop`.

## Comprendre un arrêt brutal

`GET /api/system` renvoie `readings`, les 40 derniers relevés de la machine : tâche en cours (`turn`, `load` ou `idle`), preset, RAM libre et, pour chaque carte, mémoire occupée, température, puissance, occupation et lien PCIe. Un relevé est pris toutes les 3 secondes pendant une réponse ou un chargement, toutes les minutes au repos. EngineX les écrit au fur et à mesure dans `blackbox.json`, dans son dossier de données.

Si la machine ou EngineX s’arrête sans prévenir, le démarrage suivant le signale dans les notifications avec le dernier relevé. `last_stop` garde alors tous les relevés d’avant l’arrêt. `host` vaut vrai si la machine a redémarré, faux si seul EngineX s’est arrêté. Un arrêt demandé laisse `last_stop` à `null`. Ces relevés montrent ce que faisait la machine. Ils ne prouvent pas la cause : regardez aussi le journal système de l’hôte.

## Suivre une suppression

`POST /api/sessions/{id}/deletion` supprime définitivement le fil et son dossier. Une session en cours de travail est protégée. La réponse 202 confirme la prise en charge. Interrogez ensuite `GET /api/sessions/{id}/deletion` jusqu’à `done` ou `failed`. Les étapes intermédiaires sont `waiting`, `stopping` et `cleaning`. Le serveur poursuit le travail si le navigateur se déconnecte. Le suivi est en mémoire. Après un redémarrage, vérifiez directement la présence du fil. Le DELETE historique attend la fin de la suppression.

## Brancher un banc GPU isolé

Le banc reste disponible pour les essais hors de la machine de production. Un banc connecté peut installer et lancer les profils autorisés sur sa propre machine. Il ne change jamais le moteur des sessions. Un résultat positif ne débloque pas automatiquement ces moteurs.

Sur une machine de confiance dédiée, préparez un fichier JSON privé. Générez un UUID stable avec `python3 -c 'import uuid; print(uuid.uuid4())'`. Remplacez les valeurs et les chemins de cet exemple par ceux du banc.

```json
{
  "worker": "24af059c-e52a-486f-92e9-7735bbc9ae37",
  "profiles": [{
    "engine": "qengine", "preset_id": 10, "revision": 3,
    "check": ["/opt/banc/verifier-qengine"],
    "install": ["/opt/banc/installer-qengine"],
    "test": ["/opt/banc/essayer-qengine"],
    "stopped": ["/opt/banc/verifier-arret"]
  }]
}
```

- Fixez localement chaque commande, ses arguments et les poids. Pour QEngine, exportez le script associé via `GET /api/presets/{id}/qengine/{revision}`. Il faut les poids natifs compatibles. Le GGUF du preset ne suffit pas.
- `check` doit renvoyer zéro si le moteur est installé et utilisable. `install` est facultatif. `stopped` doit renvoyer zéro uniquement après vérification de l’arrêt effectif. Un simple contrôle de processus ne suffit pas si le moteur tourne en conteneur. En cas de doute, renvoyez un code non nul.
- `test` doit arrêter le moteur même en cas d’annulation. Le banc transmet le code de sortie, la durée et les champs JSON facultatifs `text_ok`, `tools_ok` et `n_ctx`. Un champ absent indique une mesure manquante. Les sorties brutes restent sur le banc.
- Injectez `ENGINEX_URL` et `ENGINEX_ADMIN_KEY` depuis le coffre du banc et lancez `python3 scripts/engine-lab.py /opt/banc/profils.json`. Le programme contacte `POST /api/engine/lab/poll` en sortie. Il ne nécessite aucun accès au Docker d’EngineX. La clé d’administration donne des droits étendus. Réservez-la à une machine de confiance.

Une fois le profil visible sur `GET /api/engines`, envoyez `{"preset_id":10,"revision":3,"action":"check"}` à `POST /api/engine/lab/jobs`. Utilisez ensuite `install` si disponible puis `test`. Lisez `GET /api/engine/lab/jobs` ou annulez avec `POST /api/engine/lab/jobs/{id}/cancel`. Un seul travail peut occuper le banc. Une perte de contact après démarrage bloque toute relance jusqu’à confirmation de l’arrêt. Après contrôle sur place, utilisez le même fichier et l’option `--recover ID` puis redémarrez le programme.
