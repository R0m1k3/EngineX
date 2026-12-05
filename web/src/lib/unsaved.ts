// Modifications non enregistrées : les vues qui éditent un texte (Fichiers,
// Mémoire) se déclarent ici, et la coque demande avant de changer de page ou
// de fermer l'onglet.

const sources = new Set<() => boolean>();

/** Déclare une source ; renvoie de quoi la retirer (à passer à `onDestroy`). */
export function guardUnsaved(isDirty: () => boolean): () => void {
  sources.add(isDirty);
  return () => {
    sources.delete(isDirty);
  };
}

export function hasUnsaved(): boolean {
  for (const f of sources) if (f()) return true;
  return false;
}
