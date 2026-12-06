import { z } from 'zod';
import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';

export type Data = Record<string, unknown>;
const frameSchema = z.object({type:z.string(),message:z.string().optional(),stream:z.string().optional(),resource_id:z.string().optional(),error:z.union([z.string(),z.object({message:z.string()})]).optional(),event:z.object({id:z.string(),stream:z.enum(['instance','bot','channel','board','session']),resource_id:z.string(),position:z.string().regex(/^\d+$/),kind:z.string(),data:z.record(z.unknown())}).optional()}).passthrough();
type Frame = z.infer<typeof frameSchema>;
export const native = '__TAURI_INTERNALS__' in window;
let csrf = '';
let connectedOrigin = window.location.origin;
export function serverOrigin() { return connectedOrigin; }
export function setCsrf(value?: string) { csrf = value || ''; }
export class ApiError extends Error {
  constructor(public status: number, public detail: Data) { super(typeof detail.message === 'string' ? detail.message : 'Request failed'); }
}
function nativeFailure(reason:unknown):never {
  let value:unknown=reason;
  if(typeof reason==='string'){try{value=JSON.parse(reason);}catch{throw new Error(reason);}}
  const failure=z.object({status:z.number().int().min(400).max(599),error:z.object({code:z.string(),message:z.string()}).passthrough()}).safeParse(value);
  if(failure.success)throw new ApiError(failure.data.status,failure.data.error);
  throw new Error(errorText(reason));
}
const signInPath=/^\/api\/v3\/auth\/(code|magic-link)(\/verify)?$/;
/** The signed-in identity this tab renders, and how the app reacts when it ends or changes. */
const session:{userId:string|null;unauthorized:()=>void;identityChanged:()=>void}={userId:null,unauthorized:()=>{},identityChanged:()=>{}};
/** Called by the app: `userId` is who the tab shows (null when signed out). Any API 401 while
 * signed in calls `unauthorized`; a CSRF refresh that finds another user calls `identityChanged`. */
export function setSession(userId:string|null){session.userId=userId;}
export function setSessionHandlers(handlers:{unauthorized:()=>void;identityChanged:()=>void}){session.unauthorized=handlers.unauthorized;session.identityChanged=handlers.identityChanged;}
function unauthorized(path:string){if(session.userId&&!signInPath.test(path))session.unauthorized();}
export class IdentityChangedError extends ApiError {
  constructor(){super(403,{code:'identity_changed',message:'This browser signed in as someone else in another tab. The page reloaded with that account; check the result and try again.'});}
}
/** A write refused with `csrf_mismatch`: the cookie changed under this tab (a sign-in in
 * another tab). Refetch the token from `/me`; retry only if it is still the same user. */
async function refreshCsrf(signal?:AbortSignal):Promise<void> {
  const response=await fetch('/api/v3/me',{credentials:'same-origin',signal,headers:{'Accept':'application/json'}});
  if(response.status===401){unauthorized('/api/v3/me');throw new ApiError(401,{code:'unauthorized',message:'Your session ended. Sign in again.'});}
  if(!response.ok)throw new ApiError(response.status,{message:'Could not refresh the security token. Try again.'});
  const identity=z.object({user:z.object({id:z.string()}),csrf_token:z.string().nullish()}).parse(await response.json());
  if(session.userId&&identity.user.id!==session.userId){session.identityChanged();throw new IdentityChangedError();}
  setCsrf(identity.csrf_token||undefined);
}
/** `onCursor`: the pagination cursor header. `onStream`: the snapshot's realtime stream cursor (`x-stream-cursor`). */
export function api<T>(path: string, method: string, body: unknown, signal: AbortSignal | undefined, schema: z.ZodType<T,z.ZodTypeDef,unknown>, onCursor?: (cursor:string|null)=>void, onStream?: (cursor:string|null)=>void): Promise<T>;
export function api(path: string, method?: string, body?: unknown, signal?: AbortSignal, schema?: undefined, onCursor?: (cursor:string|null)=>void, onStream?: (cursor:string|null)=>void): Promise<unknown>;
export async function api(path: string, method = 'GET', body?: unknown, signal?: AbortSignal, schema?: z.ZodType<unknown,z.ZodTypeDef,unknown>, onCursor?: (cursor:string|null)=>void, onStream?: (cursor:string|null)=>void): Promise<unknown> {
  if (!path.startsWith('/api/v3/')) throw new Error('Unsupported API route');
  const query=new URL(path,location.origin).searchParams;
  const previous=path.includes('/messages?')&&(query.get('tail')==='true'||query.has('before'));
  if (native) {
    let response;
    try { response = z.object({data:z.unknown(),next_cursor:z.string().nullish(),prev_cursor:z.string().nullish(),stream_cursor:z.string().nullish()}).parse(await invoke<unknown>('starkbot_api', { method, path, body: body ?? null }).catch(nativeFailure)); }
    catch (reason) { if (reason instanceof ApiError && reason.status === 401) unauthorized(path); throw reason; }
    if (signal?.aborted) throw new DOMException('Aborted', 'AbortError');
    onCursor?.((previous?response.prev_cursor:response.next_cursor) || null);
    onStream?.(response.stream_cursor || null);
    return schema ? schema.parse(response.data) : response.data;
  }
  // Signed-out sign-in requests have no session (and so no CSRF token) to fetch.
  const unsafe=!['GET', 'HEAD'].includes(method);
  if (unsafe && !csrf && !signInPath.test(path)) {
    const response = await fetch('/api/v3/auth/csrf', { credentials: 'same-origin', signal });
    if (response.ok) setCsrf(z.object({csrf_token:z.string()}).parse(await response.json()).csrf_token);
  }
  for (let attempt = 0; ; attempt++) {
    const response = await fetch(path, { method, credentials: 'same-origin', signal, headers: { 'Accept': 'application/json', ...(body === undefined ? {} : {'Content-Type': 'application/json'}), ...(csrf ? {'X-CSRF-Token': csrf} : {}) }, body: body === undefined ? undefined : JSON.stringify(body) });
    const text = await response.text();
    let result: unknown;
    try { result = text ? JSON.parse(text) : null; } catch { if (response.status === 401) unauthorized(path); throw new ApiError(response.status, { message: text.slice(0, 400) || response.statusText }); }
    if (!response.ok) {
      const failure = z.object({error:z.object({code:z.string().optional(),message:z.string()}).passthrough()}).safeParse(result);
      const detail = failure.success ? failure.data.error : {message:response.statusText};
      if (response.status === 401) unauthorized(path);
      if (response.status === 403 && detail.code === 'csrf_mismatch' && unsafe && attempt === 0 && !signInPath.test(path)) { await refreshCsrf(signal); continue; }
      throw new ApiError(response.status, detail);
    }
    onCursor?.(response.headers.get(previous?'x-prev-cursor':'x-next-cursor'));
    onStream?.(response.headers.get('x-stream-cursor'));
    return schema ? schema.parse(result) : result;
  }
}
export async function nativeConnect(baseUrl: string, apiKey: string) {
  const result = await invoke<Data>('starkbot_connect', {baseUrl, apiKey});
  connectedOrigin = new URL(baseUrl).origin;
  return result;
}
export async function disconnect() {
  if (native) await invoke('starkbot_disconnect');
  else await api('/api/v3/auth/sign-out', 'POST', {}).catch(reason => { if (!(reason instanceof ApiError && reason.status === 401)) throw reason; });
  connectedOrigin = window.location.origin;
  setCsrf();
}
export function errorText(error: unknown): string { return error instanceof Error ? error.message : String(error); }
export function position(value: unknown): bigint { return typeof value === 'string' && /^\d+$/.test(value) ? BigInt(value) : 0n; }
export function uuid() { return crypto.randomUUID(); }
/** `instance` (resource: the nil UUID; members, bots, channels, boards), `bot` (a bot's Agent Chat activity), a channel, a board, a session. */
export type Stream = 'instance' | 'bot' | 'channel' | 'board' | 'session';
export const INSTANCE = '00000000-0000-0000-0000-000000000000';
export type Envelope = {id: string; stream: Stream; resource_id: string; position: string; kind: string; data: Data};
/** A resource reloader on a stream; `relevant` picks the events that reload it (default: all). */
type Handler = {reload: () => Promise<void>; relevant?: (event: Envelope) => boolean};
/** `cursor`: last position applied by every handler. `seen`: last position received. Until
 * `active`, the subscription waits for its `waiting` initial snapshots and then subscribes
 * from the lowest stream cursor they reported (`floor`), or from 0 if one had none. */
type Subscription = {stream: Stream; id: string; cursor: string; seen: string; active: boolean; waiting: number; floor: bigint | null; unknown: boolean; handlers: Set<Handler>; batch: Envelope[]; timer?: number; running: boolean; failures: number; /** Handlers retrying a failed first snapshot. */ retrying: number};
/** Events on one stream within this window reload each affected resource once (trailing edge). */
export const COALESCE_MS = 250;
let nativeClosing:Promise<unknown>=Promise.resolve();
/** After the socket closed with 1008 or never opened: true when `/me` says the session ended (401). */
async function sessionEnded(): Promise<boolean> {
  if (native) return false;
  try { const response = await fetch('/api/v3/me', {credentials:'same-origin',headers:{'Accept':'application/json'}}); if (response.status === 401) { unauthorized('/api/v3/me'); return true; } } catch { /* offline: keep reconnecting */ }
  return false;
}

// A stream is subscribed from the cursor of the snapshots rendered from it, so the server only
// sends later events. Events are batched per stream and acknowledged (cursor) only after every
// affected resource reloaded its canonical snapshot.
export class Realtime {
  private socket?: WebSocket;
  private unlisten?: UnlistenFn;
  private subscriptions = new Map<string, Subscription>();
  private stopped = false;
  private retry = 0;
  private timer?: number;
  private generation = 0;
  private greeted = false;
  private connection = 'Connecting';
  private failing = new Set<Subscription>();
  private notice = '';
  private noticeTimer?: number;
  private ephemeralListeners = new Set<(frame: Data) => void>();
  constructor(private status: (state: string) => void) { void this.connect(); }
  /** The pill: a transient notice, else a sync failure, else the connection state. */
  private show() { if (!this.stopped) this.status(this.notice || (this.failing.size ? 'Sync failed · retrying canonical state' : this.connection)); }
  private setConnection(state: string) { this.connection = state; this.show(); }
  /** How long an error frame shows before the pill returns to the connection state. */
  static noticeMs = 5000;
  /** First retry delay of a failed first snapshot (doubles per attempt, up to 30 s). */
  static snapshotRetryMs = 1000;
  private flash(message: string) { this.notice = message; this.show(); clearTimeout(this.noticeTimer); this.noticeTimer = window.setTimeout(() => { this.notice = ''; this.show(); }, Realtime.noticeMs); }
  private async connect() {
    if (this.stopped) return;
    const generation = ++this.generation;
    this.greeted = false;
    this.setConnection('Connecting');
    try {
      if (native) {
        await nativeClosing;
        if(this.stopped||generation!==this.generation)return;
        this.unlisten = await listen<unknown>('starkbot-realtime', event => { const frame = frameSchema.safeParse(event.payload); if (frame.success) this.receive(frame.data); });
        if (this.stopped || generation !== this.generation) { this.unlisten(); return; }
        await invoke('starkbot_realtime_connect');
      } else {
        const url = new URL('/api/v3/realtime', location.origin);
        url.protocol = location.protocol === 'https:' ? 'wss:' : 'ws:';
        const socket = new WebSocket(url);
        this.socket = socket;
        socket.onmessage = event => { try { this.receive(frameSchema.parse(JSON.parse(event.data))); } catch { this.flash('Invalid realtime frame'); } };
        socket.onerror = () => this.setConnection('Connection interrupted · drafts retained');
        // 1008: the credential stopped holding. A socket that never opened may have been refused
        // at the upgrade (401). Either way ask `/me` before reconnecting.
        socket.onclose = event => { if(this.socket===socket)this.reconnect(event.code===1008||!this.greeted); };
      }
    } catch { this.reconnect(); }
  }
  private reconnect(check = false) {
    if (this.stopped || this.timer) return;
    this.setConnection('Offline · reconnecting, drafts retained');
    this.unlisten?.(); this.unlisten = undefined;
    this.timer = window.setTimeout(() => void (async () => {
      if (check && await sessionEnded()) { this.timer = undefined; this.setConnection('Signed out'); this.stopped = true; return; }
      this.timer = undefined; void this.connect();
    })(), Math.min(30000, 750 * 2 ** Math.min(this.retry++, 5)) + Math.random() * 500);
  }
  private receive(frame: Frame) {
    if (this.stopped) return;
    if (frame.type === 'hello') {
      this.greeted = true; this.retry = 0; this.setConnection(frame.presence_available===false?'Connected · presence unavailable':'Connected');
      for (const sub of this.subscriptions.values()) if (sub.active) { sub.batch = []; sub.seen = sub.cursor; this.send({type:'subscribe', stream:sub.stream, resource_id:sub.id, after:sub.cursor}); }
    } else if (frame.type === 'event') {
      const event = frame.event;
      if (!event || !/^\d+$/.test(event.position)) return;
      for(const listener of this.ephemeralListeners)listener({...frame,resource_id:event.resource_id,stream:event.stream});
      const sub = this.subscriptions.get(`${event.stream}:${event.resource_id}`);
      if (!sub?.active || position(event.position) <= position(sub.seen)) return;
      sub.seen = event.position; sub.batch.push(event); this.schedule(sub, COALESCE_MS);
    } else if (frame.type === 'resync_required') {
      const targets = [...this.subscriptions.values()].filter(sub => sub.active && (!frame.stream || frame.stream === sub.stream) && (!frame.resource_id || frame.resource_id === sub.id));
      const head=typeof frame.position==='string'&&/^\d+$/.test(frame.position)?frame.position:'0';
      for (const sub of targets) void this.resync(sub, head);
    } else if (frame.type === 'degraded' || frame.type === 'status') this.setConnection(frame.presence_available===true?'Connected':frame.message || 'Connected · presence unavailable');
    else if (frame.type === 'closed' || frame.type === 'disconnected') this.reconnect();
    else if (frame.type === 'error') this.flash(typeof frame.error === 'string' ? frame.error : frame.error?.message || 'Realtime error');
    else for (const listener of this.ephemeralListeners) listener(frame);
  }
  private live(sub: Subscription) { return !this.stopped && this.subscriptions.get(`${sub.stream}:${sub.id}`) === sub; }
  private schedule(sub: Subscription, delay: number) {
    if (sub.timer !== undefined || sub.running) return;
    sub.timer = window.setTimeout(() => { sub.timer = undefined; void this.flush(sub); }, delay);
  }
  private async flush(sub: Subscription) {
    const events = sub.batch.filter(event => position(event.position) > position(sub.cursor)); sub.batch = [];
    if (!events.length || !this.live(sub)) return;
    sub.running = true; let delay = COALESCE_MS;
    try {
      await Promise.all([...sub.handlers].filter(handler => !handler.relevant || events.some(handler.relevant)).map(handler => handler.reload()));
      const target = events[events.length - 1].position;
      if (position(target) > position(sub.cursor)) sub.cursor = target;
      sub.failures = 0; if (!sub.retrying && this.failing.delete(sub)) this.show();
    } catch {
      sub.batch = [...events, ...sub.batch]; sub.failures++; this.failing.add(sub); this.show();
      delay = Math.min(30000, 1000 * 2 ** Math.min(sub.failures, 5));
    } finally {
      sub.running = false;
      if (sub.batch.length && this.live(sub)) this.schedule(sub, delay);
    }
  }
  /** The server dropped history past `cursor`: reload everything, then resume from its head. */
  private async resync(sub: Subscription, head: string) {
    clearTimeout(sub.timer); sub.timer = undefined; sub.batch = [];
    try {
      await Promise.all([...sub.handlers].map(handler => handler.reload()));
      if (!this.live(sub)) return;
      sub.cursor = head; sub.seen = head; sub.failures = 0; if (!sub.retrying && this.failing.delete(sub)) this.show();
      this.send({type:'subscribe',stream:sub.stream,resource_id:sub.id,after:sub.cursor});
    } catch {
      if (!this.live(sub)) return;
      sub.failures++; this.failing.add(sub); this.show();
      window.setTimeout(() => { if (this.live(sub)) void this.resync(sub, head); }, Math.min(30000, 1000 * 2 ** Math.min(sub.failures, 5)));
    }
  }
  private activate(sub: Subscription) {
    if (sub.floor === null && !sub.unknown) return;
    sub.active = true; sub.cursor = sub.unknown ? '0' : String(sub.floor); sub.seen = sub.cursor;
    this.send({type:'subscribe',stream:sub.stream,resource_id:sub.id,after:sub.cursor});
  }
  send(frame: Data) {
    if (this.stopped) return;
    if (native) void invoke('starkbot_realtime_send', {frame}).catch(() => this.flash('Realtime unavailable'));
    else if (this.socket?.readyState === WebSocket.OPEN) this.socket.send(JSON.stringify(frame));
  }
  /** Adds `reload` for events on (`stream`, `id`). Call `ready` with the stream cursor of the
   * first snapshot (`null`: it reported none; `undefined`: it failed); the stream is
   * subscribed once every pending first snapshot is ready. A failed first snapshot shows
   * Sync failed and is retried with `reload`: a later `ready(cursor)` subscribes from that
   * cursor; if the retry fails too (or reports no cursor), the stream subscribes from 0. */
  subscribe(stream: Stream, id: string, reload: () => Promise<void>, relevant?: (event: Envelope) => boolean) {
    const key = `${stream}:${id}`;
    let sub = this.subscriptions.get(key);
    if (!sub) { sub = {stream,id,cursor:'0',seen:'0',active:false,waiting:0,floor:null,unknown:false,handlers:new Set(),batch:[],running:false,failures:0,retrying:0}; this.subscriptions.set(key,sub); }
    const current = sub;
    const handler: Handler = {reload, relevant};
    current.handlers.add(handler);
    let pending = !current.active; if (pending) current.waiting++;
    let retry: number | undefined;
    const offer = (cursor: string | null | undefined) => {
      if (cursor === null) current.unknown = true;
      else if (cursor !== undefined && /^\d+$/.test(cursor)) { const value = BigInt(cursor); if (current.floor === null || value < current.floor) current.floor = value; }
      else if (cursor !== undefined) current.unknown = true;
    };
    const settle = () => {
      if (pending) { pending = false; current.waiting--; if (current.waiting === 0 && !current.active && this.live(current)) this.activate(current); }
    };
    const stopRetry = () => {
      if (retry === undefined) return;
      clearTimeout(retry); retry = undefined; current.retrying--;
      if (!current.retrying && !current.failures && this.failing.delete(current)) this.show();
    };
    const scheduleRetry = (attempt: number) => {
      retry = window.setTimeout(() => void (async () => {
        let ok = true;
        try { await reload(); } catch { ok = false; }
        if (retry === undefined || !this.live(current) || !current.handlers.has(handler)) return;
        // Still no cursor after a retry: replay the stream from 0 so its events heal the view.
        if (pending) { current.unknown = true; settle(); }
        if (ok) stopRetry(); else scheduleRetry(attempt + 1);
      })(), Math.min(30000, Realtime.snapshotRetryMs * 2 ** Math.min(attempt, 5)));
    };
    return {
      ready: (cursor: string | null | undefined) => {
        if (!this.live(current)) { pending = false; return; }
        if (cursor === undefined) {
          if (retry === undefined) { current.retrying++; this.failing.add(current); this.show(); scheduleRetry(0); }
          return;
        }
        stopRetry();
        if (current.active) { pending = false; return; }
        if (pending) { pending = false; current.waiting--; offer(cursor); }
        else if (current.waiting === 0) offer(cursor);
        if (current.waiting === 0) this.activate(current);
      },
      close: () => {
        current.handlers.delete(handler); stopRetry();
        if (!current.handlers.size) {
          clearTimeout(current.timer); current.timer = undefined;
          if (this.subscriptions.get(key) === current) this.subscriptions.delete(key);
          if (this.failing.delete(current)) this.show();
          if (current.active) this.send({type:'unsubscribe',stream,resource_id:id});
          return;
        }
        if (pending) { pending = false; current.waiting--; if (current.waiting === 0 && !current.active && this.live(current)) this.activate(current); }
      },
    };
  }
  ephemeral(handler: (frame: Data) => void) { this.ephemeralListeners.add(handler); return () => { this.ephemeralListeners.delete(handler); }; }
  close() { this.stopped = true; ++this.generation; clearTimeout(this.timer); clearTimeout(this.noticeTimer); for (const sub of this.subscriptions.values()) clearTimeout(sub.timer); this.unlisten?.(); this.socket?.close(); this.subscriptions.clear(); if (native) nativeClosing=invoke('starkbot_realtime_disconnect').catch(()=>{}); }
}
