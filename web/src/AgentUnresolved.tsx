import { date, type UnresolvedOperation } from './models';

/** Arguments that identify an operation at a glance (credentials are redacted server-side). */
const keyArguments = ['repo', 'title', 'base', 'path', 'op', 'cmd', 'branch', 'number'] as const;

function summary(operation: UnresolvedOperation): string {
 const args = operation.arguments && typeof operation.arguments === 'object' ? operation.arguments as Record<string, unknown> : {};
 return keyArguments.flatMap(key => {
  const value = args[key];
  if (value === undefined || value === null || typeof value === 'object') return [];
  const text = String(value);
  return [`${key}: ${text.length > 80 ? `${text.slice(0, 80)}…` : text}`];
 }).join(' · ');
}

/** Resolve: the session's tool calls whose outcome was never confirmed. While any is unresolved the session runs no new
 *  tools and keeps its checkout leases; a member who knows what happened marks each one as happened or not, and the
 *  paused run continues once none is left. */
export function AgentUnresolved({ operations, canWrite, busy, resolve }: {
 operations: UnresolvedOperation[]; canWrite: boolean; busy: boolean;
 resolve: (operation: UnresolvedOperation, outcome: 'not_applied' | 'applied') => void;
}) {
 return <section className="agent-unresolved" aria-label="Resolve unresolved operations">
  <h2>Resolve</h2>
  <p className="muted">{operations.length === 1 ? 'This operation’s' : 'These operations’'} outcome was never confirmed, so the session holds its checkout leases and runs no new tools. Check what actually happened (for a pull request, look on GitHub), then mark each one. Reconcile in Run actions can settle known jobs, file writes and pull requests automatically.</p>
  <ul>
   {operations.map(operation => <li key={`${operation.run_id}:${operation.tool_call_id}`}>
    <div><strong>{operation.tool}</strong> <small>{summary(operation)}</small></div>
    <small className="muted">Run {operation.run_status.replaceAll('_', ' ')} · {date(operation.created_at)}{operation.detail ? ` · ${operation.detail}` : ''}</small>
    {canWrite ? <div className="inline-actions">
     <button disabled={busy} title="It did not happen: the agent is told nothing was applied and may call it again" onClick={() => resolve(operation, 'not_applied')}>Didn’t happen</button>
     <button disabled={busy} title="It happened: the agent treats it as done (no result details are available)" onClick={() => { if (confirm(`Mark this ${operation.tool} as having happened? The agent will treat it as done.`)) resolve(operation, 'applied'); }}>Happened</button>
    </div> : <small className="muted">A project member with write access can resolve it.</small>}
   </li>)}
  </ul>
 </section>;
}
