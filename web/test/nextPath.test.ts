import {test} from 'node:test';
import assert from 'node:assert/strict';
import {nextPath} from '../src/nextPath';

const origin = 'https://stark.example';
const next = (value: string) => nextPath(`?next=${encodeURIComponent(value)}`, origin);

test('?next= keeps same-origin paths', () => {
  assert.equal(next('/bots/b1/agent/s1?tab=todo#x'), '/bots/b1/agent/s1?tab=todo#x');
  assert.equal(nextPath('', origin), '/bots');
  assert.equal(next('/sign-in?next=/x'), '/bots');
});

test('?next= rejects other origins, including encoded backslash and control characters', () => {
  for (const value of ['/%5Cevil.com', '/%09/evil.com', '/%0A/evil.com', '//evil.com', 'https://evil.com', '/\\evil.com', '/%E0%A4%A', 'evil.com'])
    assert.equal(next(value), '/bots', value);
});
