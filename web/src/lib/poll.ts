/**
 * Relevé périodique : appelle `fn` tout de suite, puis toutes les `ms`
 * millisecondes tant que l'onglet est visible, et une fois dès qu'il le
 * redevient. Un onglet caché n'interroge plus le serveur (chaque relevé du
 * moteur coûte du processeur pendant la génération). Renvoie l'arrêt.
 */
export function poll(fn: () => void, ms: number): () => void {
  const visible = () => document.visibilityState === 'visible';
  let running = false;
  const tick = async () => {
    if (!visible() || running) return;
    running = true;
    try { await fn(); } finally { running = false; }
  };
  tick();
  const timer = setInterval(tick, ms);
  document.addEventListener('visibilitychange', tick);
  return () => {
    clearInterval(timer);
    document.removeEventListener('visibilitychange', tick);
  };
}
