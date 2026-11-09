// Halt ceremony (docs/HALT-CEREMONY.md): the coordinator signs the agreed stop height P next to H.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { eventPayload } from '../coordlib.mjs';

const CHAIN = 'ab'.repeat(32);
const a = { net: 'testnet', 'chain-id': CHAIN, h: '1000', 'event-id': 'ev-h' };

test('eventPayload: --stop-height is signed next to H, and only when given', () => {
  assert.equal(eventPayload({ ...a, 'stop-height': '1060' }, 1).stop_height, 1060);
  assert.equal(eventPayload(a, 1).stop_height, undefined, 'an event without P is unchanged');
});

test('eventPayload: --stop-height must sit 1..4096 blocks past H', () => {
  assert.throws(() => eventPayload({ ...a, 'stop-height': '1000' }, 1), /1\.\.4096 blocks past/);
  assert.throws(() => eventPayload({ ...a, 'stop-height': '999' }, 1), /1\.\.4096 blocks past/);
  assert.throws(() => eventPayload({ ...a, 'stop-height': String(1000 + 4097) }, 1), /1\.\.4096 blocks past/);
  assert.throws(() => eventPayload({ ...a, 'stop-height': 'x' }, 1), /positive block number/);
  assert.equal(eventPayload({ ...a, 'stop-height': String(1000 + 4096) }, 1).stop_height, 5096);
});
