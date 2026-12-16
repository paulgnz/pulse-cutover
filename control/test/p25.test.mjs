// node --test control/test/*.test.mjs
// Phase 25: after a round that ended HALTED its event stayed active and the next publish got 409 "event … is active" with
// no way forward named. The 409 now says which closing message the relay takes for that event, with the coord.mjs line.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtempSync, writeFileSync, readFileSync, mkdirSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createHash, generateKeyPairSync, sign } from 'node:crypto';

const ADMIN_TOKEN = 'test-admin-token-0123456789';
const HERE = dirname(fileURLToPath(import.meta.url));
const CHAIN = '71ee83bcf52142d61019d95f9cc5427ba6a0d7ff8accd9e2088ae2abeaf3d3dd';
const sha = (s) => createHash('sha256').update(s).digest('hex');
const BPS = ['bpa', 'bpb', 'bpc', 'bpd', 'bpe'];
const TOK = Object.fromEntries(BPS.map((p, i) => [p, String(i + 1).repeat(64)]));
const { publicKey, privateKey } = generateKeyPairSync('ed25519');
const PUBHEX = publicKey.export({ format: 'der', type: 'spki' }).subarray(-32).toString('hex');
const signed = (payload) => { const p = JSON.stringify(payload); return { payload: p, key: PUBHEX, sig: sign(null, Buffer.from(p), privateKey).toString('hex') }; };
const procs = [];
after(() => procs.forEach((p) => p.kill('SIGKILL')));
const CUT = 408462434;

function setup() {
  const dir = mkdtempSync(join(tmpdir(), 'mc-p25-'));
  writeFileSync(join(dir, 'networks.json'), JSON.stringify({ networks: [{ id: 'testnet', name: 'XPR Network', label: 'Testnet', chain_id: CHAIN,
    rpc: [], coordinators: [PUBHEX], static_producers: true }] }));
  writeFileSync(join(dir, 'tokens.json'), JSON.stringify(Object.fromEntries(BPS.map((p) => [sha(TOK[p]), { network: 'testnet', producer: p }]))));
  mkdirSync(join(dir, 'state'));
  writeFileSync(join(dir, 'state', 'admin.token'), ADMIN_TOKEN);
  return dir;
}
function start(dir) {
  const proc = spawn(process.execPath, [join(HERE, '..', 'server.js')], { env: { ...process.env, ADMIN_TOKEN_FILE: join(dir, 'state', 'admin.token'), PORT: '0', MC_OFFLINE: '1',
    NETWORKS: join(dir, 'networks.json'), TOKENS: join(dir, 'tokens.json'), COORD_FILE: join(dir, 'state', 'coord.json') } });
  procs.push(proc);
  return new Promise((ok, ko) => {
    let out = '';
    proc.stdout.on('data', (d) => { out += d; const m = out.match(/on 127\.0\.0\.1:(\d+)/); if (m) ok({ base: `http://127.0.0.1:${m[1]}`, proc }); });
    proc.stderr.on('data', (d) => { out += d; });
    proc.on('exit', (c) => ko(new Error(`server exited ${c}: ${out}`)));
    setTimeout(() => ko(new Error('server did not start: ' + out)), 8000);
  });
}
const kill = (proc) => new Promise((ok) => { proc.once('exit', ok); proc.kill('SIGKILL'); });
const fixture = () => JSON.parse(readFileSync(join(HERE, 'fixtures', 'rc5-report.json'), 'utf8'));
const net = async (base) => (await (await fetch(`${base}/api/status`)).json()).networks.find((n) => n.id === 'testnet');
const post = (base, payload) => fetch(`${base}/api/coord/testnet`, { method: 'POST', body: JSON.stringify(signed({ network: 'testnet', ...payload })) });
const evHash = async (base) => sha((await (await fetch(`${base}/api/coord/testnet`)).json()).event.payload);
function reporter(base, startTs = Date.now() - 25e3) {
  let t = startTs;
  return async (producer, ceremony) => {
    for (;;) {
      const r = await fetch(`${base}/api/report`, { method: 'POST', headers: { authorization: `Bearer ${TOK[producer]}` },
        body: JSON.stringify({ ...fixture(), producer, network: 'testnet', role: 'producer', instance_id: 'a'.repeat(32), ts: new Date(t += 3100).toISOString(),
          source: { head: CUT, lib: CUT, chain_id: CHAIN }, coord: { event_id: 'ev-1', h: CUT, accepted: true, armed: true },
          ceremony: { ...fixture().ceremony, evidence: { h: CUT }, ...ceremony } }) });
      if (r.status !== 429) return r;
      await new Promise((ok) => setTimeout(ok, 3100));
    }
  };
}
async function armedEvent(base, extra = {}) {
  assert.equal((await post(base, { type: 'event', event_id: 'ev-1', h: CUT, chain_id: CHAIN, roster: BPS.map((producer) => ({ producer })), quorum: 5, ...extra })).status, 200);
  assert.equal((await post(base, { type: 'arm', event_id: 'ev-1', event_hash: await evHash(base), issued_at_ms: Date.now() })).status, 200);
}

const exitRep = (state = 'ABORTED', extra = {}) => ({ state, evidence: { h: CUT }, transitions: [{ state: 'ARMED', ts: '2026-10-16T00:00:00Z' }, { state, ts: '2026-10-16T00:01:00Z' }], ...extra });
const sleep = (ms) => new Promise((ok) => setTimeout(ok, ms));
const TARGET = { blockchain_id: 'TargetChainAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA', head: CUT + 50, head_id: null, after_cut_id: 'a1'.repeat(32) };
// Reports that are fresh for only ~4 s (the silence window is 45 s for the fixture's interval): the s1c "beacons stopped" case.
// Each producer reports once, 41 s in the past, 50 ms apart.
function shortLived(base) {
  let t = Date.now() - 41e3;
  return (producer, ceremony) => fetch(`${base}/api/report`, { method: 'POST', headers: { authorization: `Bearer ${TOK[producer]}` },
    body: JSON.stringify({ ...fixture(), producer, network: 'testnet', role: 'producer', instance_id: 'a'.repeat(32), ts: new Date(t += 50).toISOString(),
      source: { head: CUT, lib: CUT, chain_id: CHAIN }, coord: { event_id: 'ev-1', h: CUT, accepted: true, armed: true },
      ceremony: { ...fixture().ceremony, evidence: { h: CUT }, ...ceremony } }) });
}


test('phase 25: HALTED after creation -> the 409 names `complete`, which the relay then accepts, and the next event publishes', async () => {
  const dir = setup();
  const { base, proc } = await start(dir);
  await armedEvent(base);
  const send = reporter(base);
  for (const p of BPS) assert.equal((await send(p, { state: 'HALTED', ignition_started: true, create_started: true, target: TARGET })).status, 200);
  const r = await post(base, { type: 'event', event_id: 'ev-2', h: CUT + 1000, chain_id: CHAIN, roster: BPS.map((producer) => ({ producer })), quorum: 5 });
  assert.equal(r.status, 409);
  const b = await r.json();
  assert.equal(b.active_event_id, 'ev-1');
  assert.equal(b.armed, true);
  assert.equal(b.close_with, 'complete', JSON.stringify(b));
  assert.match(b.error, /event ev-1 is active \(armed and went forward/);
  assert.match(b.close_cmd, /^node control\/coord\.mjs complete --url <relay> --net testnet --event-id ev-1 --key <coordinator\.pem> --event-file ev-1\.event\.json$/);
  // A plain abort is what reset scripts sent before: refused for this event. The named `complete` is accepted.
  assert.equal((await post(base, { type: 'abort', event_id: 'ev-1', event_hash: await evHash(base) })).status, 409);
  assert.equal((await post(base, { type: 'complete', event_id: 'ev-1', event_hash: await evHash(base) })).status, 200);
  assert.equal((await post(base, { type: 'event', event_id: 'ev-2', h: CUT + 1000, chain_id: CHAIN, roster: BPS.map((producer) => ({ producer })), quorum: 5 })).status, 200);
  await kill(proc);
});
test('phase 25: an event never armed -> the 409 names `abort` (complete would be refused)', async () => {
  const dir = setup();
  const { base, proc } = await start(dir);
  assert.equal((await post(base, { type: 'event', event_id: 'ev-1', h: CUT, chain_id: CHAIN, roster: BPS.map((producer) => ({ producer })), quorum: 5 })).status, 200);
  const r = await post(base, { type: 'event', event_id: 'ev-2', h: CUT + 1000, chain_id: CHAIN });
  assert.equal(r.status, 409);
  const b = await r.json();
  assert.equal(b.close_with, 'abort');
  assert.equal(b.armed, false);
  assert.match(b.error, /published, never armed/);
  assert.equal((await post(base, { type: 'complete', event_id: 'ev-1', event_hash: await evHash(base) })).status, 409);
  assert.equal((await post(base, { type: 'abort', event_id: 'ev-1', event_hash: await evHash(base) })).status, 200);
  await kill(proc);
});
test('phase 25: armed, stopped before chain creation (FROZEN) -> the 409 names `abort`, which is accepted; HALTED counts as forward', async () => {
  const dir = setup();
  const { base, proc } = await start(dir);
  await armedEvent(base);
  const send = reporter(base);
  const tr = (s) => ({ state: s, create_started: false, ignition_started: false, transitions: [{ state: 'ARMED', ts: '2026-10-16T00:00:00Z' }, { state: s, ts: '2026-10-16T00:01:00Z' }] });
  for (const p of BPS) assert.equal((await send(p, tr('FROZEN'))).status, 200);
  const b = await (await post(base, { type: 'event', event_id: 'ev-2', h: CUT + 1000, chain_id: CHAIN })).json();
  assert.equal(b.close_with, 'abort', JSON.stringify(b));
  assert.match(b.error, /armed, not seen past chain creation/);
  // The relay counts HALTED as past creation (control/lib.mjs PAST) whatever the step: then it names `complete`.
  for (const p of BPS) assert.equal((await send(p, tr('HALTED'))).status, 200);
  const b2 = await (await post(base, { type: 'event', event_id: 'ev-2', h: CUT + 1000, chain_id: CHAIN })).json();
  assert.equal(b2.close_with, 'complete', JSON.stringify(b2));
  await kill(proc);
});
