import { test } from 'node:test';
import assert from 'node:assert/strict';
import { reconnect, advance } from '../src/lib/history.ts';

const items = Array.from({length:450}, (_,i) => ({seq:i+1,item_id:'i'+i}));
function page(before=451) {
  const end = before - 1;
  return {items:items.slice(Math.max(0,end-200),end),more:end>200,turns:[{id:String(end)}]};
}
test('250 messages reçus hors ligne, sans perte ni doublon', async () => {
  const pages = [];
  await reconnect(items.slice(0,200),false,page,p=>pages.push(p),()=>true);
  assert.equal(pages[0].items.length,200);
  assert.deepEqual(pages.at(-1).items,items);
  assert.equal(pages.at(-1).more,false);
  assert.deepEqual(pages.map(p=>p.turns[0].id),['450','250']);
});
test('un retour arrière remplace les messages, une réponse périmée est ignorée',async()=>{
  await reconnect(items,false,()=>page(61),p=>assert.deepEqual(p.items,items.slice(0,60)),()=>true);
  await reconnect(items,false,page,()=>assert.fail(),()=>false);
});
test('instantané, doublon, perte, changement de génération',()=>{
  const cursor={stream:'',last:0};
  const move=(sequence,stream_id='a',event='codex')=>advance(cursor,event,{sequence,stream_id});
  assert.equal(move(4,'a','snapshot'),'apply');
  assert.equal(move(4),'ignore');
  assert.equal(move(5),'apply');
  assert.equal(move(7),'reconnect');
  assert.equal(move(6,'b'),'reconnect');
  assert.equal(move(0,'b','snapshot'),'apply');
  assert.equal(move(1,'b'),'apply');
});
