# NemoChonk sur deux cartes inégales

QEngine coupe chaque expert de NemoChonk en deux moitiés, une par carte. Quand la
seconde carte a moins de mémoire et un lien PCIe plus étroit (RTX 5060 Ti 16 Go en x8
et RTX 3060 12 Go en x4), elle garde moins d'experts en VRAM, lit plus en mémoire vive,
moins vite, et l'autre carte l'attend à chaque couche.

`share.patch` s'applique à QEngine 2.7.3 (licence MIT, <https://github.com/bpx03/QEngine>)
et ajoute :

- `M5_ER2`, à la compilation : lignes de chaque expert, sur 4 096, gardées par la
  première carte. 2 048 redonne le partage d'origine, 2 688 est le maximum des noyaux ;
- `M5_W1_MORE`, au lancement : moitiés w1 de tant d'experts de plus en VRAM, moitiés w2
  d'autant de moins. Un pas lit w1 en entier et 18 % seulement de w2 ;
- `M5_PROMOTE_MS`, au lancement : durée maximale d'un échange d'experts, 4 ms sinon.

`build.sh <lignes> <dossier>` compile la bibliothèque pour deux cartes RTX 30xx ou 50xx,
avec les outils CUDA 13.1 que `cuda.py` télécharge et vérifie. Compter un quart d'heure.

Partages publiés : 2 560 (62,5 %), autant d'experts en VRAM sur les deux cartes ; 2 688
(65,6 %), moins d'octets à lire sur le lien étroit.

## Publier une nouvelle version

1. Changer `version` avec la recette : le flux `qengine-nemo` compile et publie sous ce
   nom. Une version publiée n'est jamais remplacée, les EngineX installés vérifient sa somme.
2. Reporter le nom dans `native::version`, l'adresse, la taille et la somme dans
   `crates/server/src/motors.json`, et le partage dans `qengine::SHARES`.
