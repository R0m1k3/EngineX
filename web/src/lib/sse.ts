// Flux SSE d'une session. EventSource se reconnecte seul après une coupure
// de réseau ; le serveur renvoie alors un `snapshot` complet, qui suffit à se
// resynchroniser. Il ne se reconnecte PAS quand le serveur répond autre chose
// qu'un flux (401 d'une session expirée, 502 du proxy pendant une mise à
// jour) : ce cas est repris ici, avec retour à l'écran de connexion si la
// session est perdue.

import { advance } from './history';
import { sessionAlive } from './api';

export type Handlers = Record<string, (data: any) => void>;

const listeners = new Set<() => void>();
export function onFeedChange(reload: () => void) {
  listeners.add(reload);
  return () => { listeners.delete(reload); };
}
export function feedChanged() {
  for (const reload of listeners) reload();
}

const RETRY_MIN = 1000;
const RETRY_MAX = 15000;

export function openEvents(url: string, handlers: Handlers, onState?: (open: boolean) => void): () => void {
  let es: EventSource | null = null;
  let stopped = false;
  let timer: ReturnType<typeof setTimeout> | null = null;
  let delay = RETRY_MIN;
  const cursor = {stream: '', last: 0};

  const connect = () => {
    timer = null;
    const cur = new EventSource(url, { withCredentials: true });
    es = cur;
    for (const [name, fn] of Object.entries(handlers)) {
      cur.addEventListener(name, (ev) => {
        try {
          if (stopped || es !== cur) return;
          const data = JSON.parse((ev as MessageEvent).data);
          const action = advance(cursor, name, data);
          if (action === 'ignore') return;
          if (action === 'reconnect') {
            es = null;
            cur.close();
            onState?.(false);
            timer = setTimeout(connect, 100);
            return;
          }
          fn(data);
        } catch (err) {
          console.error(`événement ${name} illisible`, err);
        }
      });
    }
    cur.onopen = () => {
      delay = RETRY_MIN;
      onState?.(true);
    };
    cur.onerror = async () => {
      onState?.(false);
      // CONNECTING : le navigateur réessaie de lui-même.
      if (cur.readyState !== EventSource.CLOSED || stopped || es !== cur) return;
      const wait = delay;
      delay = Math.min(delay * 2, RETRY_MAX);
      if (!(await sessionAlive()) || stopped || es !== cur) return;
      timer = setTimeout(connect, wait);
    };
  };
  connect();

  return () => {
    stopped = true;
    if (timer) clearTimeout(timer);
    es?.close();
  };
}
