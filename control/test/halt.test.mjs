// Halt ceremony (docs/HALT-CEREMONY.md): the coordinator signs the agreed stop height P, the declaration digest, the
// frozen schedule version and the published schedule hash next to H.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { eventPayload } from '../coordlib.mjs';

const CHAIN = 'ab'.repeat(32);
const a = { net: 'testnet', 'chain-id': CHAIN, h: '1000', 'event-id': 'ev-h' };
const halt = { 'declaration-digest': 'DD'.repeat(32), 'schedule-version': '7', 'schedule-sha256': '5C'.repeat(32) };

test('eventPayload: --stop-height is signed next to H with the declaration digest and schedule version', () => {
  const p = eventPayload({ ...a, ...halt, 'stop-height': '1060' }, 1);
  assert.equal(p.stop_height, 1060);
  assert.equal(p.declaration_digest, 'dd'.repeat(32));
  assert.equal(p.schedule_version, 7);
  assert.equal(p.schedule_sha256, '5c'.repeat(32));
  const plain = eventPayload(a, 1);
  assert.equal(plain.stop_height, undefined, 'an event without P is unchanged');
  assert.equal(plain.declaration_digest, undefined);
  assert.equal(plain.schedule_sha256, undefined);
});

test('eventPayload: --stop-height must sit 1..4096 blocks past H and carry the declaration', () => {
  assert.throws(() => eventPayload({ ...a, ...halt, 'stop-height': '1000' }, 1), /1\.\.4096 blocks past/);
  assert.throws(() => eventPayload({ ...a, ...halt, 'stop-height': '999' }, 1), /1\.\.4096 blocks past/);
  assert.throws(() => eventPayload({ ...a, ...halt, 'stop-height': String(1000 + 4097) }, 1), /1\.\.4096 blocks past/);
  assert.throws(() => eventPayload({ ...a, ...halt, 'stop-height': 'x' }, 1), /positive block number/);
  assert.equal(eventPayload({ ...a, ...halt, 'stop-height': String(1000 + 4096) }, 1).stop_height, 5096);
  assert.throws(() => eventPayload({ ...a, ...halt, 'stop-height': '1060', 'declaration-digest': undefined }, 1), /--declaration-digest/);
  assert.throws(() => eventPayload({ ...a, ...halt, 'stop-height': '1060', 'schedule-version': undefined }, 1), /--schedule-version/);
  assert.throws(() => eventPayload({ ...a, ...halt, 'stop-height': '1060', 'schedule-sha256': undefined }, 1), /--schedule-sha256/);
  assert.throws(() => eventPayload({ ...a, ...halt, 'stop-height': '1060', 'schedule-sha256': 'ab' }, 1), /--schedule-sha256/);
  assert.throws(() => eventPayload({ ...a, 'schedule-sha256': '5c'.repeat(32) }, 1), /need --stop-height/);
  assert.throws(() => eventPayload({ ...a, ...halt }, 1), /need --stop-height/);
});
