import assert from 'node:assert/strict';
import { test } from 'node:test';
import { parseIdent } from '../src/doctor.ts';

test('parseIdent reads name and email from the committer identity line', () => {
  assert.deepEqual(parseIdent('Test Owner <owner@example.com> 1763251200 +0530\n'), {
    name: 'Test Owner',
    email: 'owner@example.com',
  });
  assert.deepEqual(parseIdent('A <B> C <c@example.com> 1 -0800'), { name: 'A <B> C', email: 'c@example.com' });
});

test('parseIdent returns null for output that is not an identity line', () => {
  assert.equal(parseIdent(''), null);
  assert.equal(parseIdent('Test Owner <owner@example.com>'), null);
});
