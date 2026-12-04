import { useState, type ReactNode } from 'react';
import { z } from 'zod';
import { pretty, type Plan, type ToolCall, type TraceEvent, type TranscriptEntry } from './models';
import { Markdown } from './Markdown';
import { planStatusLabels } from './PlanReview';
import { errorText } from './transport';

export interface ToolContext {
 plans: Plan[];
 /** Opens a `propose_plan` call (review if pending, otherwise its history entry) in the side panel. */
 openPlan: (callId: string) => void;
 /** Trace events of the latest run; source of live subagent activity. */
 liveTrace: TraceEvent[];
 /** Finds the trace events of the run that executed a `task` call. */
 loadTaskTrace: (callId: string) => Promise<TraceEvent[]>;
}
type Outcome = {content: unknown; error: boolean};
const record = z.record(z.unknown());
const resultSchema = z.object({content: z.unknown(), is_error: z.boolean().optional()});
const text = (value: unknown) => typeof value === 'string' ? value : undefined;
const field = (value: unknown, key: string) => { const parsed = record.safeParse(value); return parsed.success ? parsed.data[key] : undefined; };
const errorOf = (outcome: Outcome) => text(field(outcome.content, 'error')) || (typeof outcome.content === 'string' ? outcome.content : pretty(outcome.content));

/** A tool message's text is the serialized `ToolResult`; transcript truncation can make it invalid JSON. */
export function toolOutcome(entry?: TranscriptEntry): Outcome | undefined {
 if (!entry) return undefined;
 try {
  const parsed = resultSchema.safeParse(JSON.parse(entry.text));
  if (parsed.success) return {content: parsed.data.content, error: entry.is_error || !!parsed.data.is_error};
 } catch { /* fall through to raw text */ }
 return {content: entry.text, error: entry.is_error};
}

export function ToolCallView({call, result, context}: {call: ToolCall; result?: TranscriptEntry; context: ToolContext}) {
 const outcome = toolOutcome(result);
 const input = record.safeParse(call.arguments).data || {};
 let body: ReactNode;
 switch (call.name) {
  case 'todo': body = <TodoTool input={input} outcome={outcome}/>; break;
  case 'propose_plan': body = <PlanTool call={call} input={input} outcome={outcome} context={context}/>; break;
  case 'skill': body = <SkillTool input={input} outcome={outcome}/>; break;
  case 'task': body = <TaskTool call={call} input={input} outcome={outcome} context={context}/>; break;
  case 'read': case 'grep': case 'glob': case 'bash': case 'edit': case 'write': body = <CompactTool name={call.name} input={input} outcome={outcome}/>; break;
  default: body = <ToolHead icon="⚙" name={call.name} target="" outcome={outcome}/>;
 }
 return <div className={`agent-tool agent-tool-${call.name.replace(/[^a-z0-9_-]/gi, '')}${outcome?.error ? ' agent-tool-failed' : ''}`}>
  {body}
  <details className="agent-tool-raw"><summary>Raw JSON</summary><pre>{pretty({id: call.id, name: call.name, arguments: call.arguments, result: outcome ? {content: outcome.content, is_error: outcome.error} : null})}</pre></details>
 </div>;
}

/** Tool messages whose call is not on the loaded transcript page (e.g. older history). */
export function OrphanToolResult({entry}: {entry: TranscriptEntry}) {
 const outcome = toolOutcome(entry)!;
 return <div className={`agent-tool${outcome.error ? ' agent-tool-failed' : ''}`}><ToolHead icon="↳" name="Tool result" target={entry.tool_call_id || ''} outcome={outcome}/><details className="agent-tool-raw"><summary>Raw JSON</summary><pre>{pretty(outcome.content)}</pre></details></div>;
}

function ToolHead({icon, name, target, outcome, children}: {icon: string; name: string; target: string; outcome?: Outcome; children?: ReactNode}) {
 return <div className="agent-tool-head"><span className="agent-tool-icon" aria-hidden="true">{icon}</span><span className="agent-tool-name">{name}</span>{target && <code className="agent-tool-target" title={target}>{target}</code>}{children}<ToolState outcome={outcome}/></div>;
}
function ToolState({outcome}: {outcome?: Outcome}) {
 return outcome ? outcome.error ? <span className="agent-tool-state agent-tool-state-error">Failed</span> : null : <span className="agent-tool-state agent-tool-state-running" role="status">Running…</span>;
}
function ToolError({outcome}: {outcome?: Outcome}) {
 return outcome?.error ? <p className="agent-tool-error">{errorOf(outcome)}</p> : null;
}

const todoItems = (value: unknown) => z.array(z.string()).safeParse(value).data || [];
function todoSummary(input: Record<string, unknown>): string {
 const target = text(input.task) || text(input.phase);
 switch (input.op) {
  case 'init': {
   const list = z.array(z.object({items: z.array(z.unknown()).optional()}).passthrough()).safeParse(input.list).data;
   const phases = list ? list.length : 1;
   const tasks = list ? list.reduce((sum, phase) => sum + (phase.items?.length || 0), 0) : todoItems(input.items).length;
   return `init · ${phases} ${phases === 1 ? 'phase' : 'phases'} / ${tasks} ${tasks === 1 ? 'task' : 'tasks'}`;
  }
  case 'start': return `◐ start: ${target || ''}`;
  case 'done': return `✓ done: ${target || 'all tasks'}`;
  case 'drop': return `⊘ drop: ${target || 'all tasks'}`;
  case 'block': return `⚠ block: ${target || ''}${text(input.reason) ? ` — ${input.reason}` : ''}`;
  case 'unblock': return `↺ unblock: ${target || ''}`;
  case 'rm': return `✕ remove: ${target || 'all tasks'}`;
  case 'append': { const count = todoItems(input.items).length; return `+ append ${count} ${count === 1 ? 'task' : 'tasks'} to ${text(input.phase) || 'phase'}`; }
  case 'view': return 'view list';
  default: return typeof input.op === 'string' ? input.op : 'update';
 }
}
function TodoTool({input, outcome}: {input: Record<string, unknown>; outcome?: Outcome}) {
 const summary = !outcome?.error ? text(field(outcome?.content, 'summary')) : undefined;
 return <><ToolHead icon="☑" name="Todo" target="" outcome={outcome}><span className="agent-tool-summary" title={summary}>{todoSummary(input)}</span></ToolHead><ToolError outcome={outcome}/></>;
}

function PlanTool({call, input, outcome, context}: {call: ToolCall; input: Record<string, unknown>; outcome?: Outcome; context: ToolContext}) {
 const plan = context.plans.find(item => item.call_id === call.id);
 const status = plan ? planStatusLabels[plan.status] : !outcome ? 'Awaiting review' : outcome.error ? 'Not approved' : 'Approved';
 const body = text(input.body) || plan?.body || '';
 return <section className="agent-plan-card">
  <header><span className="agent-tool-icon" aria-hidden="true">▤</span><div><span className="agent-plan-card-eyebrow">Proposed plan</span><h3>{text(input.title) || plan?.title || 'Untitled plan'}</h3></div><span className={`agent-plan-status agent-plan-status-${plan?.status || (outcome ? outcome.error ? 'denied' : 'approved' : 'pending')}`}>{status}</span></header>
  {plan?.note && <p className="agent-plan-note"><strong>Requested changes:</strong> {plan.note}</p>}
  {!plan && outcome?.error && <p className="agent-tool-error">{errorOf(outcome)}</p>}
  <div className="inline-actions"><button type="button" onClick={() => context.openPlan(call.id)}>Open plan</button></div>
  {body && <details><summary>Plan body</summary><Markdown text={body}/></details>}
 </section>;
}

function SkillTool({input, outcome}: {input: Record<string, unknown>; outcome?: Outcome}) {
 if (input.op === 'list') {
  const skills = z.array(z.object({name: z.string(), description: z.string().optional(), source: z.string().optional()}).passthrough()).safeParse(field(outcome?.content, 'skills')).data;
  return <><ToolHead icon="✧" name="Skills" target="" outcome={outcome}><span className="agent-tool-summary">{skills ? `${skills.length} available` : 'list'}</span></ToolHead><ToolError outcome={outcome}/>
   {!!skills?.length && <details className="agent-tool-output"><summary>Available skills</summary><ul className="agent-skill-list">{skills.map(skill => <li key={`${skill.source}:${skill.name}`}><code>{skill.name}</code>{skill.source === 'repository' && <span className="badge">repo</span>}{skill.description && <span> — {skill.description}</span>}</li>)}</ul></details>}</>;
 }
 const name = text(field(outcome?.content, 'name')) || text(input.name) || '';
 const source = field(outcome?.content, 'source');
 const owner = source === 'repository' ? 'repo' : text(field(outcome?.content, 'owner_name'));
 const path = text(field(outcome?.content, 'path')) || text(input.path);
 const body = !outcome?.error ? text(field(outcome?.content, 'body')) : undefined;
 const notice = text(field(outcome?.content, 'notice'));
 return <><ToolHead icon="✧" name={outcome && !outcome.error ? 'Loaded skill' : 'Load skill'} target={path ? `${name} · ${path}` : name} outcome={outcome}>{owner && <span className="agent-tool-summary">{owner}</span>}</ToolHead><ToolError outcome={outcome}/>
  {body !== undefined && <details className="agent-tool-output"><summary>Skill body{field(outcome?.content, 'truncated') === true ? ' (truncated)' : ''}</summary>{notice && <p className="muted">{notice}</p>}<Markdown text={body}/></details>}</>;
}

const childStartSchema = z.object({tool_call_id: z.string(), call: z.object({name: z.string(), arguments: z.unknown()}).optional()});
const childResultSchema = z.object({tool_call_id: z.string(), result: z.unknown()});
type ChildActivity = {id: string; name: string; target: string; done: boolean; error: boolean; output: unknown};
function childActivity(events: TraceEvent[], callId: string): ChildActivity[] {
 const prefix = `${callId}:child:`;
 const items = new Map<string, ChildActivity>();
 for (const event of events) {
  if (event.kind === 'task_tool_start') {
   const data = childStartSchema.safeParse(event.data).data;
   if (!data?.tool_call_id.startsWith(prefix)) continue;
   const input = record.safeParse(data.call?.arguments).data || {};
   items.set(data.tool_call_id, {id: data.tool_call_id, name: data.call?.name || 'tool', target: text(input.path) || text(input.pattern) || text(input.op) || '', done: false, error: false, output: undefined});
  } else if (event.kind === 'task_tool_result') {
   const data = childResultSchema.safeParse(event.data).data;
   const item = data && items.get(data.tool_call_id);
   if (item) { item.done = true; item.error = field(data.result, 'is_error') === true; item.output = field(data.result, 'content') ?? data.result; }
  }
 }
 return [...items.values()];
}
function TaskTool({call, input, outcome, context}: {call: ToolCall; input: Record<string, unknown>; outcome?: Outcome; context: ToolContext}) {
 const [loaded, setLoaded] = useState<TraceEvent[]>();
 const [loading, setLoading] = useState(false), [error, setError] = useState('');
 const live = childActivity(context.liveTrace, call.id);
 const activity = loaded ? childActivity(loaded, call.id) : live;
 const prompt = text(input.prompt) || '';
 const answer = text(field(outcome?.content, 'text'));
 const status = text(field(outcome?.content, 'status'));
 const childError = text(field(outcome?.content, 'error'));
 return <section className="agent-task-card">
  <ToolHead icon="⧉" name="Subagent" target={prompt.split('\n')[0].slice(0, 160)} outcome={outcome}>{status && <span className="agent-tool-summary">{status.replaceAll('_', ' ')}</span>}</ToolHead>
  {prompt.includes('\n') || prompt.length > 160 ? <details className="agent-tool-output"><summary>Prompt</summary><p className="agent-task-prompt">{prompt}</p></details> : null}
  {!!activity.length && <ol className="agent-task-activity" aria-label="Subagent tool calls">{activity.map(item => <li key={item.id} className={item.error ? 'agent-task-activity-failed' : ''}><span aria-hidden="true">{item.done ? item.error ? '✕' : '✓' : '…'}</span><strong>{item.name}</strong>{item.target && <code>{item.target}</code>}{!item.done && <span className="sr-only">running</span>}</li>)}</ol>}
  {!activity.length && outcome && !loaded && <div className="inline-actions"><button type="button" disabled={loading} onClick={() => { setLoading(true); setError(''); context.loadTaskTrace(call.id).then(setLoaded, reason => setError(errorText(reason))).finally(() => setLoading(false)); }}>{loading ? 'Loading activity…' : 'Show subagent activity'}</button></div>}
  {loaded && !activity.length && <p className="muted">No recorded subagent tool calls.</p>}
  {error && <p className="agent-tool-error">{error}</p>}
  {answer ? <div className="agent-task-answer"><span className="agent-plan-card-eyebrow">Findings</span><Markdown text={answer}/></div> : outcome?.error && <p className="agent-tool-error">{childError || errorOf(outcome)}</p>}
 </section>;
}

const outputKeys = ['output', 'stdout', 'content', 'text', 'diff', 'matches', 'files', 'entries'];
function outputText(content: unknown): string {
 if (typeof content === 'string') return content;
 const map = record.safeParse(content).data;
 if (!map) return pretty(content);
 for (const key of outputKeys) {
  const value = map[key];
  if (typeof value === 'string') return [value, text(map.stderr)].filter(Boolean).join('\n');
  if (Array.isArray(value) && value.every(item => typeof item === 'string')) return value.join('\n');
 }
 return pretty(content);
}
const toolIcons: Record<string, string> = {read: '▭', grep: '⌕', glob: '⌕', bash: '$', edit: '✎', write: '✎'};
function CompactTool({name, input, outcome}: {name: string; input: Record<string, unknown>; outcome?: Outcome}) {
 const target = name === 'bash' ? text(input.command) || text(input.cmd) || '' : name === 'grep' || name === 'glob' ? [text(input.pattern), text(input.path)].filter(Boolean).join(' in ') : text(input.path) || text(input.file_path) || '';
 const exit = field(outcome?.content, 'exit_code');
 return <><ToolHead icon={toolIcons[name]} name={name} target={target} outcome={outcome}>{typeof exit === 'number' && <span className="agent-tool-summary">exit {exit}</span>}</ToolHead>
  {outcome && <details className="agent-tool-output" open={outcome.error}><summary>{outcome.error ? 'Error output' : 'Output'}</summary><pre>{outcome.error ? errorOf(outcome) : outputText(outcome.content)}</pre></details>}</>;
}
