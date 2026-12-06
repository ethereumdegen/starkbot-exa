import {FakeSocket, json, requests, routes, sleep} from './setup';
import {after, beforeEach, test} from 'node:test';
import assert from 'node:assert/strict';
import {api, ApiError, IdentityChangedError, Realtime, setCsrf, setSession, setSessionHandlers, type Envelope} from '../src/transport';

const live: Realtime[] = [];
function connect() {
  const states: string[] = [];
  const realtime = new Realtime(state => states.push(state));
  live.push(realtime);
  const socket = FakeSocket.last!;
  socket.open();
  return {realtime, socket, states};
}
let position = 0;
function event(stream: Envelope['stream'], resource_id: string, kind = 'session.updated', data: Record<string, unknown> = {}) {
  return {type: 'event', event: {id: crypto.randomUUID(), stream, resource_id, position: String(++position), kind, data}};
}
const counter = () => { const reload = async () => { reload.count++; }; reload.count = 0; return reload; };
let unauthorized = 0, identityChanged = 0;
beforeEach(() => {
  routes.clear(); requests.length = 0; position = 0; unauthorized = 0; identityChanged = 0;
  setSession(null); setCsrf();
  setSessionHandlers({unauthorized: () => { unauthorized++; setSession(null); }, identityChanged: () => { identityChanged++; }});
});
after(() => { for (const realtime of live) realtime.close(); });

test('a stream is subscribed from its snapshot cursor, never from 0 when one is known', () => {
  const {realtime, socket} = connect();
  const first = realtime.subscribe('session', 's1', async () => {});
  const second = realtime.subscribe('session', 's1', async () => {});
  assert.equal(socket.subscribes().length, 0, 'waits for the first snapshots');
  first.ready('50');
  assert.equal(socket.subscribes().length, 0);
  second.ready('40');
  assert.deepEqual(socket.subscribes(), [{type: 'subscribe', stream: 'session', resource_id: 's1', after: '40'}], 'the lowest snapshot cursor');
  // A snapshot that reported no cursor falls back to a full replay.
  realtime.subscribe('bot', 'b1', async () => {}).ready(null);
  assert.equal(socket.subscribes()[1].after, '0');
  // A handler added later joins the live subscription without resubscribing.
  realtime.subscribe('session', 's1', async () => {}).ready('60');
  assert.equal(socket.subscribes().length, 2);
});

test('a failed first snapshot shows Sync failed and subscribes from the cursor of the retried snapshot', async () => {
  Realtime.snapshotRetryMs = 20;
  const {realtime, socket, states} = connect();
  let handle: {ready: (cursor: string | null | undefined) => void};
  // The retry reload is the resource's loader: it succeeds and reports its cursor through `ready`.
  handle = realtime.subscribe('bot', 'b2', async () => { handle.ready('70'); });
  handle.ready(undefined);
  assert.equal(socket.subscribes().length, 0);
  assert.equal(states.at(-1), 'Sync failed · retrying canonical state');
  await sleep(100);
  assert.deepEqual(socket.subscribes(), [{type: 'subscribe', stream: 'bot', resource_id: 'b2', after: '70'}]);
  assert.equal(states.at(-1), 'Connected');
});

test('a first snapshot whose retries keep failing subscribes from 0 and keeps showing Sync failed', async () => {
  Realtime.snapshotRetryMs = 20;
  const {realtime, socket, states} = connect();
  let failing = true;
  const handle = realtime.subscribe('bot', 'b3', async () => { if (failing) throw new Error('503'); handle.ready('9'); });
  handle.ready(undefined);
  await sleep(60);
  assert.deepEqual(socket.subscribes(), [{type: 'subscribe', stream: 'bot', resource_id: 'b3', after: '0'}]);
  assert.equal(states.at(-1), 'Sync failed · retrying canonical state');
  failing = false;
  await sleep(200);
  assert.equal(states.at(-1), 'Connected', 'a later successful retry clears the pill');
  assert.equal(socket.subscribes().length, 1, 'no second subscribe');
});

test('a replayed burst reloads each resource once per window', async () => {
  const {realtime, socket} = connect();
  const reload = counter();
  realtime.subscribe('session', 's1', reload).ready('0');
  for (let index = 0; index < 200; index++) socket.receive(event('session', 's1'));
  await sleep(400);
  assert.equal(reload.count, 1, '200 events, one reload');
  // Live events spread over 1 s: at most one reload per 250 ms.
  for (let index = 0; index < 20; index++) { socket.receive(event('session', 's1')); await sleep(50); }
  await sleep(400);
  assert.ok(reload.count >= 3 && reload.count <= 6, `reloads: ${reload.count}`);
  // The acknowledged cursor is the last event: a reconnect resumes from it.
  socket.receive({type: 'hello'});
  assert.equal(socket.subscribes().at(-1)!.after, String(position));
});

test('instance activity reloads only the lists it affects', async () => {
  const {realtime, socket} = connect();
  const channels = counter(), bots = counter(), boards = counter();
  const instance = '00000000-0000-0000-0000-000000000000';
  const activity = (pattern: RegExp) => (event: Envelope) => event.kind === 'instance.activity' && pattern.test(String(event.data.action));
  realtime.subscribe('instance', instance, channels, activity(/^chat\./)).ready('0');
  realtime.subscribe('instance', instance, bots, event => event.kind.startsWith('bot.')).ready('0');
  realtime.subscribe('instance', instance, boards, activity(/^board\./)).ready('0');
  for (let index = 0; index < 10; index++) socket.receive(event('instance', instance, 'instance.activity', {action: 'chat.send'}));
  await sleep(400);
  assert.deepEqual([channels.count, bots.count, boards.count], [1, 0, 0]);
  socket.receive(event('instance', instance, 'bot.created'));
  await sleep(400);
  assert.deepEqual([channels.count, bots.count, boards.count], [1, 1, 0]);
});

test('the connection pill recovers after a failed reload and after an error frame', async () => {
  Realtime.noticeMs = 50;
  const {realtime, socket, states} = connect();
  let fail = true;
  realtime.subscribe('session', 's1', async () => { if (fail) { fail = false; throw new Error('503'); } }).ready('0');
  socket.receive(event('session', 's1'));
  await sleep(400);
  assert.equal(states.at(-1), 'Sync failed · retrying canonical state');
  await sleep(2300);
  assert.equal(states.at(-1), 'Connected', 'the retried reload succeeded');
  socket.receive({type: 'error', error: {code: 'not_found', message: 'resource not found'}});
  assert.equal(states.at(-1), 'resource not found');
  await sleep(100);
  assert.equal(states.at(-1), 'Connected');
});

test('a socket closed with 1008 whose session ended stops reconnecting and signs out', async () => {
  setSession('u1');
  routes.set('/api/v3/me', () => json({error: {code: 'unauthorized', message: 'valid authentication required'}}, 401));
  const {socket, states} = connect();
  const sockets = FakeSocket.all.length;
  socket.drop(1008);
  await sleep(1400);
  assert.equal(unauthorized, 1);
  assert.equal(states.at(-1), 'Signed out');
  await sleep(1400);
  assert.equal(FakeSocket.all.length, sockets, 'no reconnect');
});

test('a socket closed while the session still holds reconnects', async () => {
  setSession('u1');
  routes.set('/api/v3/me', () => json({user: {id: 'u1'}, csrf_token: 't'}));
  const {socket} = connect();
  const sockets = FakeSocket.all.length;
  socket.drop(1008);
  await sleep(1400);
  assert.equal(unauthorized, 0);
  assert.equal(FakeSocket.all.length, sockets + 1);
});

test('any API 401 while signed in calls the sign-out handler; signed out it does not', async () => {
  routes.set('/api/v3/bots', () => json({error: {code: 'unauthorized', message: 'valid authentication required'}}, 401));
  await assert.rejects(api('/api/v3/bots'), (error: unknown) => error instanceof ApiError && error.status === 401);
  assert.equal(unauthorized, 0);
  setSession('u1');
  await assert.rejects(api('/api/v3/bots'));
  assert.equal(unauthorized, 1);
});

test('csrf_mismatch refetches the token and retries once for the same user', async () => {
  setSession('u1'); setCsrf('stale');
  routes.set('/api/v3/me', () => json({user: {id: 'u1'}, csrf_token: 'fresh'}));
  routes.set('POST /api/v3/commands', (_method, init) => new Headers(init.headers).get('x-csrf-token') === 'fresh'
    ? json({ok: true})
    : json({error: {code: 'csrf_mismatch', message: 'the CSRF token does not match this browser session'}}, 403));
  assert.deepEqual(await api('/api/v3/commands', 'POST', {}), {ok: true});
  assert.deepEqual(requests.filter(request => request.path === '/api/v3/commands').map(request => request.csrf), ['stale', 'fresh']);
  // A token that still does not match is not retried again.
  routes.set('/api/v3/me', () => json({user: {id: 'u1'}, csrf_token: 'still-wrong'}));
  setCsrf('stale'); requests.length = 0;
  await assert.rejects(api('/api/v3/commands', 'POST', {}), (error: unknown) => error instanceof ApiError && error.detail.code === 'csrf_mismatch');
  assert.equal(requests.filter(request => request.path === '/api/v3/commands').length, 2);
  // A plain `forbidden` is an authority refusal: no refetch, no retry.
  routes.set('POST /api/v3/commands', () => json({error: {code: 'forbidden', message: 'insufficient authority'}}, 403));
  requests.length = 0;
  await assert.rejects(api('/api/v3/commands', 'POST', {}));
  assert.deepEqual(requests.map(request => request.path), ['/api/v3/commands']);
});

test('csrf_mismatch after another account signed in reloads the app instead of retrying', async () => {
  setSession('u1'); setCsrf('stale');
  routes.set('/api/v3/me', () => json({user: {id: 'u2'}, csrf_token: 'other'}));
  routes.set('POST /api/v3/auth/sign-out', () => json({error: {code: 'csrf_mismatch', message: 'mismatch'}}, 403));
  await assert.rejects(api('/api/v3/auth/sign-out', 'POST', {}), (error: unknown) => error instanceof IdentityChangedError);
  assert.equal(identityChanged, 1);
  assert.equal(requests.filter(request => request.path === '/api/v3/auth/sign-out').length, 1, 'never replayed as the other user');
});
