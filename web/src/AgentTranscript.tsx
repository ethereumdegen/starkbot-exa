import type { z } from 'zod';
import { memberSchema, type TranscriptEntry } from './models';
import { OrphanToolResult, ToolCallView, type ToolContext } from './AgentTools';

/** Shared transcript: tool results render inside their call (paired by `tool_call_id`), hidden reminders collapse. */
export function AgentTranscript({entries, members, context}: {entries: TranscriptEntry[]; members: z.infer<typeof memberSchema>[]; context: ToolContext}) {
 const calls = new Set(entries.flatMap(entry => entry.tool_calls.map(call => call.id)));
 const results = new Map(entries.flatMap(entry => entry.role === 'tool' && entry.tool_call_id ? [[entry.tool_call_id, entry] as const] : []));
 const author = (entry: TranscriptEntry) => entry.role === 'assistant' ? 'Agent' : entry.author_name || members.find(member => member.user_id === entry.user_id)?.display_name || entry.user_id || entry.role;
 return <div className="agent-messages" role="log" aria-label="Shared agent transcript" aria-relevant="additions text">
  {entries.map((entry, index) => {
   if (entry.role === 'tool') return entry.tool_call_id && calls.has(entry.tool_call_id) ? null : <article className="agent-message agent-message-tool" key={index}><OrphanToolResult entry={entry}/></article>;
   const reminder = entry.role === 'user' && /^\s*<system-reminder>/.test(entry.text);
   if (reminder) {
    const body = entry.text.replace(/^\s*<system-reminder>\s*/, '').replace(/\s*<\/system-reminder>\s*$/, '');
    return <details className="agent-system-note" key={index}><summary>{/edited the todo list/i.test(body) ? `Todo list edited${entry.user_id ? ` by ${author(entry)}` : ''}` : 'Reminder sent to the agent'}</summary><p>{body}</p></details>;
   }
   return <article className={`agent-message agent-message-${entry.role === 'user' ? 'user' : 'assistant'}${entry.is_error ? ' agent-message-failed' : ''}`} key={index}>
    <header><strong>{author(entry)}</strong>{entry.is_error && <span>Failed</span>}</header>
    {entry.invoke_skill && <span className="agent-skill-chip" title="Skill invoked with this message">✧ /skill:{entry.invoke_skill}</span>}
    {entry.text && <div className="agent-message-text">{entry.text}</div>}
    {entry.tool_calls.map(call => <ToolCallView key={call.id} call={call} result={results.get(call.id)} context={context}/>)}
   </article>;
  })}
 </div>;
}
