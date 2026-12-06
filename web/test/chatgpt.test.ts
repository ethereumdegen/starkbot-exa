import {test} from 'node:test';
import assert from 'node:assert/strict';
import {MANAGE_USAGE_URL, PASTE_INSTRUCTIONS, chatgptMetadata, looksLikeCallback, mentionsManageUsage} from '../src/chatgptPlanHelpers';

test('only the loopback callback address with a state is accepted for pasting', () => {
  assert.ok(looksLikeCallback('http://127.0.0.1:1455/auth/callback?code=abc&state=xyz&client_id=oaiapp_1'));
  assert.ok(looksLikeCallback('  http://127.0.0.1:1455/auth/callback?error=access_denied&state=xyz  '));
  for (const text of [
    '',
    'code=abc&state=xyz',
    'http://localhost:1455/auth/callback?code=abc&state=xyz',
    'http://127.0.0.1:1456/auth/callback?code=abc&state=xyz',
    'http://127.0.0.1:1455/callback?code=abc&state=xyz',
    'https://127.0.0.1:1455/auth/callback?code=abc&state=xyz',
    'http://127.0.0.1:1455/auth/callback?code=abc',
  ]) assert.equal(looksLikeCallback(text), false, text);
  assert.match(PASTE_INSTRUCTIONS, /can't be reached at 127\.0\.0\.1/);
});

test('usage-limit run errors are recognized by their Manage usage link', () => {
  assert.ok(mentionsManageUsage(`ChatGPT plan usage limit reached. Manage usage: ${MANAGE_USAGE_URL} (HTTP 429)`));
  assert.equal(mentionsManageUsage('Provider request failed (HTTP 500)'), false);
  assert.equal(mentionsManageUsage(null), false);
});

test('connection metadata tolerates missing or partial fields and never needs tokens', () => {
  assert.deepEqual(chatgptMetadata(undefined).models, []);
  const meta = chatgptMetadata({status:'needs_reconnect',status_reason:'refresh refused (invalid_grant)',email:'owner@example.com',models:[{id:'gpt-6.2-sol',name:'GPT-6.2 Sol'}]});
  assert.equal(meta.status, 'needs_reconnect');
  assert.equal(meta.models[0].id, 'gpt-6.2-sol');
  assert.deepEqual(chatgptMetadata({models:'not a list'}).models, []);
});
