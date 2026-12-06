// Browser globals for `src/transport.ts` under Node: a fake WebSocket and a scripted fetch.
export type Sent = Record<string, unknown>;
export class FakeSocket {
  static OPEN = 1;
  static last: FakeSocket | undefined;
  static all: FakeSocket[] = [];
  readyState = 0;
  sent: Sent[] = [];
  onmessage?: (event: {data: string}) => void;
  onerror?: () => void;
  onclose?: (event: {code: number}) => void;
  constructor(public url: string) { FakeSocket.last = this; FakeSocket.all.push(this); }
  send(data: string) { this.sent.push(JSON.parse(data)); }
  close() { this.readyState = 3; }
  open() { this.readyState = 1; this.receive({type: 'hello'}); }
  receive(frame: Sent) { this.onmessage?.({data: JSON.stringify(frame)}); }
  drop(code: number) { this.readyState = 3; this.onclose?.({code}); }
  subscribes() { return this.sent.filter(frame => frame.type === 'subscribe'); }
}
export type Route = (method: string, init: RequestInit) => Response | Promise<Response>;
export const routes = new Map<string, Route>();
export const requests: {method: string; path: string; csrf: string | null}[] = [];
const g = globalThis as Record<string, unknown>;
g.window = globalThis;
g.location = new URL('http://localhost:8080/bots');
g.WebSocket = FakeSocket;
g.fetch = async (input: string, init: RequestInit = {}) => {
  const path = new URL(input, 'http://localhost:8080').pathname;
  const method = init.method || 'GET';
  const headers = new Headers(init.headers);
  requests.push({method, path, csrf: headers.get('x-csrf-token')});
  const route = routes.get(`${method} ${path}`) || routes.get(path);
  if (!route) return new Response(JSON.stringify({error: {code: 'not_found', message: 'resource not found'}}), {status: 404});
  return route(method, init);
};
export function json(body: unknown, status = 200, headers: Record<string, string> = {}) { return new Response(JSON.stringify(body), {status, headers: {'content-type': 'application/json', ...headers}}); }
export { setTimeout as sleep } from 'node:timers/promises';
