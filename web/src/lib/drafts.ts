// Message pas encore envoyé de chaque session, gardé dans ce navigateur :
// changer de session ou recharger la page ne le perd plus.

import type { Waiting } from './api';

export type Draft = Pick<Waiting, 'text' | 'images'>;

const key = (id: string) => `enginex.draft.${id}`;

export function loadDraft(id: string): Draft {
  try {
    const d = JSON.parse(localStorage.getItem(key(id)) ?? 'null');
    if (typeof d?.text === 'string' && Array.isArray(d.images)) return d;
  } catch { /* Stockage désactivé ou contenu illisible. */ }
  return { text: '', images: [] };
}

export function saveDraft(id: string, d: Draft) {
  try {
    if (d.text || d.images.length) localStorage.setItem(key(id), JSON.stringify(d));
    else localStorage.removeItem(key(id));
  } catch { /* Stockage désactivé ou plein : le message reste à l'écran. */ }
}
