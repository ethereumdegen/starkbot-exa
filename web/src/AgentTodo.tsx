import { useState } from 'react';
import { todoStatusSchema, type TodoPhase, type TodoState, type TodoStatus } from './models';
import { useAction, ErrorNotice } from './state';

export const todoGlyphs: Record<TodoStatus, string> = {pending: '☐', in_progress: '◐', completed: '☑', abandoned: '⊘', blocked: '⚠'};
const statusLabels: Record<TodoStatus, string> = {pending: 'Pending', in_progress: 'In progress', completed: 'Completed', abandoned: 'Abandoned', blocked: 'Blocked'};
const closed = (status: TodoStatus) => status === 'completed' || status === 'abandoned';

/** One-line progress strip above the composer; hidden while the list is empty. */
export function TodoHud({phases, open, onOpen}: {phases: TodoPhase[]; open: boolean; onOpen: () => void}) {
 const tasks = phases.flatMap(phase => phase.tasks);
 if (!tasks.length) return null;
 const done = tasks.filter(task => closed(task.status)).length;
 const current = tasks.find(task => task.status === 'in_progress');
 const blocked = tasks.filter(task => task.status === 'blocked').length;
 return <button type="button" className="agent-todo-hud" aria-expanded={open} aria-controls="agent-side-panel" onClick={onOpen}>
  {done === tasks.length ? <span className="agent-todo-hud-done">☑ All tasks complete</span> : <>
   <span className="agent-todo-hud-progress">{done}/{tasks.length}</span>
   <span className="agent-todo-hud-current">{current ? `◐ ${current.content}` : 'No task in progress'}</span>
   {!!blocked && <span className="agent-todo-hud-blocked">⚠ {blocked} blocked</span>}
  </>}
 </button>;
}

/** Side-panel body: phase tree, plus an editor for members with write access while no run is active. */
export function TodoPanel({todo, canWrite, runActive, save}: {todo?: TodoState; canWrite: boolean; runActive: boolean; save: (phases: TodoPhase[], revision: number) => Promise<void>}) {
 const [draft, setDraft] = useState<{phases: TodoPhase[]; revision: number} | null>(null);
 const action = useAction();
 if (!todo) return null;
 if (draft) return <TodoEditor draft={draft.phases} change={phases => setDraft({...draft, phases})} busy={action.busy} error={action.error} cancel={() => { setDraft(null); action.setError(''); }} save={() => void action.run(async () => { await save(draft.phases, draft.revision); setDraft(null); })}/>;
 return <div className="agent-todo">
  {!todo.phases.length && <p className="muted">No todo list yet. The agent creates one for multi-step work; it lives for this server session only.</p>}
  {todo.phases.map(phase => <section key={phase.name} className="agent-todo-phase">
   <h3>{phase.name}<span>{phase.tasks.filter(task => closed(task.status)).length}/{phase.tasks.length}</span></h3>
   <ul>{phase.tasks.map(task => <li key={task.content} className={`agent-todo-task agent-todo-${task.status}`}><span className="agent-todo-glyph" title={statusLabels[task.status]} aria-label={statusLabels[task.status]}>{todoGlyphs[task.status]}</span><span><span className="agent-todo-content">{task.content}</span>{task.status === 'blocked' && task.blocker && <small className="agent-todo-blocker">{task.blocker}</small>}</span></li>)}</ul>
  </section>)}
  {canWrite && <div className="inline-actions"><button type="button" disabled={runActive} title={runActive ? 'Wait for the current run to finish before editing the todo list.' : undefined} onClick={() => setDraft({phases: structuredClone(todo.phases), revision: todo.revision})}>{todo.phases.length ? 'Edit todo list' : 'Create todo list'}</button></div>}
  {canWrite && runActive && <p className="muted">Editing is available when no run is active.</p>}
 </div>;
}

function TodoEditor({draft, change, busy, error, cancel, save}: {draft: TodoPhase[]; change: (phases: TodoPhase[]) => void; busy: boolean; error: string; cancel: () => void; save: () => void}) {
 const phase = (index: number, value: Partial<TodoPhase>) => change(draft.map((item, at) => at === index ? {...item, ...value} : item));
 const move = <T,>(items: T[], from: number, to: number) => { const next = items.slice(); const [item] = next.splice(from, 1); next.splice(to, 0, item); return next; };
 return <form className="agent-todo-editor" onSubmit={event => { event.preventDefault(); save(); }}>
  <ErrorNotice message={error}/>
  <fieldset disabled={busy}><legend className="sr-only">Todo list</legend>
   {draft.map((item, index) => <section key={index} className="agent-todo-edit-phase">
    <div className="agent-todo-edit-row"><label className="agent-todo-edit-name">Phase<input required maxLength={120} value={item.name} onChange={event => phase(index, {name: event.target.value})}/></label><button type="button" className="danger" aria-label={`Remove phase ${item.name}`} onClick={() => change(draft.filter((_, at) => at !== index))}>Remove phase</button></div>
    <ol>{item.tasks.map((task, taskIndex) => <li key={taskIndex} className="agent-todo-edit-task">
     <div className="agent-todo-edit-row">
      <label className="agent-todo-edit-status"><span className="sr-only">Status</span><select value={task.status} onChange={event => { const status = todoStatusSchema.parse(event.target.value); phase(index, {tasks: item.tasks.map((value, at) => at === taskIndex ? {...value, status, blocker: status === 'blocked' ? value.blocker : null} : value)}); }}>{todoStatusSchema.options.map(status => <option key={status} value={status}>{todoGlyphs[status]} {statusLabels[status]}</option>)}</select></label>
      <label className="agent-todo-edit-content"><span className="sr-only">Task</span><input required maxLength={1000} value={task.content} onChange={event => phase(index, {tasks: item.tasks.map((value, at) => at === taskIndex ? {...value, content: event.target.value} : value)})}/></label>
     </div>
     {task.status === 'blocked' && <label className="agent-todo-edit-blocker">Blocker<input maxLength={500} value={task.blocker || ''} onChange={event => phase(index, {tasks: item.tasks.map((value, at) => at === taskIndex ? {...value, blocker: event.target.value.replace(/\s*\n\s*/g, ' ')} : value)})}/></label>}
     <div className="inline-actions">
      <button type="button" disabled={taskIndex === 0} aria-label={`Move ${task.content} up`} onClick={() => phase(index, {tasks: move(item.tasks, taskIndex, taskIndex - 1)})}>↑</button>
      <button type="button" disabled={taskIndex === item.tasks.length - 1} aria-label={`Move ${task.content} down`} onClick={() => phase(index, {tasks: move(item.tasks, taskIndex, taskIndex + 1)})}>↓</button>
      <button type="button" aria-label={`Remove ${task.content}`} onClick={() => phase(index, {tasks: item.tasks.filter((_, at) => at !== taskIndex)})}>Remove</button>
     </div>
    </li>)}</ol>
    <button type="button" onClick={() => phase(index, {tasks: [...item.tasks, {content: '', status: 'pending'}]})}>Add task</button>
   </section>)}
   <div className="inline-actions"><button type="button" onClick={() => change([...draft, {name: '', tasks: []}])}>Add phase</button></div>
   <div className="inline-actions agent-todo-edit-actions"><button className="primary" type="submit">Save todo list</button><button type="button" onClick={cancel}>Cancel</button></div>
  </fieldset>
  <p className="muted">Saving tells the agent about your edit on its next turn.</p>
 </form>;
}
