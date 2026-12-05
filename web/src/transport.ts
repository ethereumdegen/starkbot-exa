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
export function api<T>(path: string, method: string, body: unknown, signal: AbortSignal | undefined, schema: z.ZodType<T,z.ZodTypeDef,unknown>, onCursor?: (cursor:string|null)=>void): Promise<T>;
export function api(path: string, method?: string, body?: unknown, signal?: AbortSignal, schema?: undefined, onCursor?: (cursor:string|null)=>void): Promise<unknown>;
export async function api(path: string, method = 'GET', body?: unknown, signal?: AbortSignal, schema?: z.ZodType<unknown,z.ZodTypeDef,unknown>, onCursor?: (cursor:string|null)=>void): Promise<unknown> {
  if (!path.startsWith('/api/v3/')) throw new Error('Unsupported API route');
  const query=new URL(path,location.origin).searchParams;
  const previous=path.includes('/messages?')&&(query.get('tail')==='true'||query.has('before'));
  if (native) {
    const response = z.object({data:z.unknown(),next_cursor:z.string().nullish(),prev_cursor:z.string().nullish()}).parse(await invoke<unknown>('starkbot_api', { method, path, body: body ?? null }).catch(nativeFailure));
    if (signal?.aborted) throw new DOMException('Aborted', 'AbortError');
    onCursor?.((previous?response.prev_cursor:response.next_cursor) || null);
    return schema ? schema.parse(response.data) : response.data;
  }
  // Signed-out sign-in requests have no session (and so no CSRF token) to fetch.
  if (!['GET', 'HEAD'].includes(method) && !csrf && !/^\/api\/v3\/auth\/(code|magic-link)(\/verify)?$/.test(path)) {
    const response = await fetch('/api/v3/auth/csrf', { credentials: 'same-origin', signal });
    if (response.ok) setCsrf(z.object({csrf_token:z.string()}).parse(await response.json()).csrf_token);
  }
  const response = await fetch(path, { method, credentials: 'same-origin', signal, headers: { 'Accept': 'application/json', ...(body === undefined ? {} : {'Content-Type': 'application/json'}), ...(csrf ? {'X-CSRF-Token': csrf} : {}) }, body: body === undefined ? undefined : JSON.stringify(body) });
  const text = await response.text();
  let result: unknown;
  try { result = text ? JSON.parse(text) : null; } catch { throw new ApiError(response.status, { message: text.slice(0, 400) || response.statusText }); }
  if (!response.ok) { const failure = z.object({error:z.object({code:z.string().optional(),message:z.string()}).passthrough()}).safeParse(result); throw new ApiError(response.status, failure.success ? failure.data.error : {message:response.statusText}); }
  onCursor?.(response.headers.get(previous?'x-prev-cursor':'x-next-cursor'));
  return schema ? schema.parse(result) : result;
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
type Subscription = {stream: Stream; id: string; cursor: string; handlers: Set<(event?: Envelope) => Promise<void>>; chain: Promise<void>};
let nativeClosing:Promise<unknown>=Promise.resolve();

// Cursors are acknowledged only after canonical snapshots have been applied. Subscriptions
// are installed before reads; serialized reloads close the snapshot/subscribe race.
export class Realtime {
  private socket?: WebSocket;
  private unlisten?: UnlistenFn;
  private subscriptions = new Map<string, Subscription>();
  private stopped = false;
  private retry = 0;
  private timer?: number;
  private generation = 0;
  private ephemeralListeners = new Set<(frame: Data) => void>();
  constructor(private status: (state: string) => void) { void this.connect(); }
  private async connect() {
    if (this.stopped) return;
    const generation = ++this.generation;
    this.status('Connecting');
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
        socket.onmessage = event => { try { this.receive(frameSchema.parse(JSON.parse(event.data))); } catch { this.status('Invalid realtime frame'); } };
        socket.onerror = () => this.status('Connection interrupted · drafts retained');
        socket.onclose = () => { if(this.socket===socket)this.reconnect(); };
      }
    } catch { this.reconnect(); }
  }
  private reconnect() {
    if (this.stopped || this.timer) return;
    this.status('Offline · reconnecting, drafts retained');
    this.unlisten?.(); this.unlisten = undefined;
    this.timer = window.setTimeout(() => { this.timer = undefined; void this.connect(); }, Math.min(30000, 750 * 2 ** Math.min(this.retry++, 5)) + Math.random() * 500);
  }
  private receive(frame: Frame) {
    if (this.stopped) return;
    if (frame.type === 'hello') {
      this.retry = 0; this.status(frame.presence_available===false?'Connected · presence unavailable':'Connected');
      for (const sub of this.subscriptions.values()) this.send({type:'subscribe', stream:sub.stream, resource_id:sub.id, after:sub.cursor});
    } else if (frame.type === 'event') {
      const event = frame.event;
      if (!event || !/^\d+$/.test(event.position)) return;
      for(const listener of this.ephemeralListeners)listener({...frame,resource_id:event.resource_id,stream:event.stream});
      const sub = this.subscriptions.get(`${event.stream}:${event.resource_id}`);
      if (!sub) return;
      sub.chain = sub.chain.then(async () => {
        if (position(event.position) <= position(sub.cursor)) return;
        await Promise.all([...sub.handlers].map(handler => handler(event)));
        if (position(event.position) > position(sub.cursor)) sub.cursor = event.position;
      }).catch(() => { this.status('Sync failed · retrying canonical state'); this.send({type:'subscribe',stream:sub.stream,resource_id:sub.id,after:sub.cursor}); });
    } else if (frame.type === 'resync_required') {
      const targets = [...this.subscriptions.values()].filter(sub => (!frame.stream || frame.stream === sub.stream) && (!frame.resource_id || frame.resource_id === sub.id));
      const head=typeof frame.position==='string'?frame.position:'0';
      for (const sub of targets) { sub.cursor = '0'; sub.chain = sub.chain.then(async () => { await Promise.all([...sub.handlers].map(handler => handler())); if(position(head)>position(sub.cursor))sub.cursor=head; this.send({type:'subscribe',stream:sub.stream,resource_id:sub.id,after:sub.cursor}); }).catch(() => this.status('Resync failed · reconnect to retry')); }
    } else if (frame.type === 'degraded' || frame.type === 'status') this.status(frame.presence_available===true?'Connected':frame.message || 'Connected · presence unavailable');
    else if (frame.type === 'closed' || frame.type === 'disconnected') this.reconnect();
    else if (frame.type === 'error') this.status(typeof frame.error === 'string' ? frame.error : frame.error?.message || 'Realtime error');
    else for (const listener of this.ephemeralListeners) listener(frame);
  }
  send(frame: Data) {
    if (this.stopped) return;
    if (native) void invoke('starkbot_realtime_send', {frame}).catch(() => this.status('Realtime unavailable'));
    else if (this.socket?.readyState === WebSocket.OPEN) this.socket.send(JSON.stringify(frame));
  }
  subscribe(stream: Stream, id: string, handler: (event?: Envelope) => Promise<void>) {
    const key = `${stream}:${id}`;
    let sub = this.subscriptions.get(key);
    if (!sub) { sub = {stream,id,cursor:'0',handlers:new Set(),chain:Promise.resolve()}; this.subscriptions.set(key,sub); this.send({type:'subscribe',stream,resource_id:id,after:'0'}); }
    sub.handlers.add(handler);
    return () => { sub!.handlers.delete(handler); if (!sub!.handlers.size) { this.subscriptions.delete(key); this.send({type:'unsubscribe',stream,resource_id:id}); } };
  }
  snapshot(stream: Stream, id: string, cursor: unknown) { const sub = this.subscriptions.get(`${stream}:${id}`); if (sub && position(cursor) > position(sub.cursor)) sub.cursor = String(cursor); }
  ephemeral(handler: (frame: Data) => void) { this.ephemeralListeners.add(handler); return () => { this.ephemeralListeners.delete(handler); }; }
  close() { this.stopped = true; ++this.generation; clearTimeout(this.timer); this.unlisten?.(); this.socket?.close(); this.subscriptions.clear(); if (native) nativeClosing=invoke('starkbot_realtime_disconnect').catch(()=>{}); }
}
