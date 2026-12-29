import type { SessionDetail, StoredItem } from './api';

type Page = Pick<SessionDetail, 'items' | 'turns' | 'more'>;

// Les numéros peuvent être discontinus après une restauration. Seul un
// identifiant commun à la même position prouve le recouvrement des pages.
export async function reconnect(
  cached: StoredItem[], more: boolean,
  fetchPage: (before?: number) => Promise<SessionDetail>,
  show: (page: Page, latest: SessionDetail, bridging: boolean) => void,
  current: () => boolean,
) {
  const latest = await fetchPage();
  const ids = new Map(cached.map(i => [i.seq, i.item_id]));
  let page = latest;
  let items: StoredItem[] = [];
  while (current()) {
    const first = page.items[0]?.seq;
    if (first != null && items.length && first >= items[0].seq) throw new Error('Le curseur de la conversation n’avance plus.');
    items = [...page.items, ...items];
    const overlap = page.items.some(i => ids.get(i.seq) === i.item_id);
    const bridge = !!(cached.length && page.more && first != null && !overlap && first > cached[0].seq);
    const prefix = overlap && page.more ? cached.filter(i => i.seq < first) : [];
    show({ items: [...prefix, ...items], turns: page.turns, more: prefix.length ? more : page.more }, latest, bridge);
    if (!bridge || !current()) return;
    page = await fetchPage(first);
  }
}

export function advance(cursor: { stream: string; last: number }, name: string, data: {stream_id?: string; sequence?: number}) {
  if (data.sequence == null || !data.stream_id) return 'apply';
  if (name !== 'snapshot') {
    if (cursor.stream !== data.stream_id || data.sequence > cursor.last + 1) return 'reconnect';
    if (data.sequence <= cursor.last) return 'ignore';
  }
  cursor.stream = data.stream_id;
  cursor.last = data.sequence;
  return 'apply';
}
