import { useEffect, useId, useLayoutEffect, useRef, useState, type KeyboardEvent, type RefObject } from 'react';
import { Link } from 'react-router-dom';
import { skillSummaryListSchema } from './models';
import { ErrorNotice, useResource } from './state';
import { PlanUsage } from './ChatGPTPlan';

export interface AgentComposerProps {
 message: string;
 change: (value: string) => void;
 mode: string;
 setMode: (mode: string) => void;
 runActive: boolean;
 planMode: boolean;
 sending: boolean;
 busy: boolean;
 sendDisabled: boolean;
 submit: () => void;
 textarea: RefObject<HTMLTextAreaElement | null>;
 compositionActive: RefObject<boolean>;
 mobile: boolean;
 error: string;
 /** Why the selected provider can't start a new turn (shown when a new turn is selected). */
 providerIssue?: string;
 /** Before the first run: switch this session to a usable provider in one click. */
 switchProvider?: {name: string; run: () => void};
 settingsPath: string;
 /** Selected model ID, shown under the input. */
 model: string;
 modelSaveHint: boolean;
 /** The session's provider is the ChatGPT plan: show "Using ChatGPT plan" and Manage usage. */
 planUsage?: boolean;
 /** `GET …/sessions/{id}/skills`, fetched once the user starts typing `/skill:`. */
 skillsPath: string;
}

export function AgentComposer({message, change, mode, setMode, runActive, planMode, sending, busy, sendDisabled, submit, textarea, compositionActive, mobile, error, providerIssue, switchProvider, settingsPath, model, modelSaveHint, planUsage, skillsPath}: AgentComposerProps) {
 const [caret, setCaret] = useState<number | null>(null);
 const [focused, setFocused] = useState(false), [composing, setComposing] = useState(false);
 const [dismissed, setDismissed] = useState<string | null>(null), [activeIndex, setActiveIndex] = useState(0);
 const [wantsSkills, setWantsSkills] = useState(false);
 const list = useRef<HTMLUListElement>(null);
 const listId = useId();
 const match = caret === null ? null : /(?:^|\s)\/skill:([^\s]*)$/.exec(message.slice(0, caret));
 const token = match && caret !== null ? {start: caret - match[1].length - 7, query: match[1], end: caret} : null;
 const signature = token ? `${token.start}:${token.end}:${token.query}` : null;
 const pickerOpen = focused && !composing && token !== null && signature !== dismissed;
 useEffect(() => { if (pickerOpen) setWantsSkills(true); }, [pickerOpen]);
 useEffect(() => { setWantsSkills(false); }, [skillsPath]);
 const skills = useResource(wantsSkills ? skillsPath : null, skillSummaryListSchema);
 const query = token?.query.toLocaleLowerCase() || '';
 const options = pickerOpen ? (skills.data || []).filter(skill => skill.name.toLocaleLowerCase().includes(query)).sort((a, b) => Number(b.name.toLocaleLowerCase().startsWith(query)) - Number(a.name.toLocaleLowerCase().startsWith(query))).slice(0, 8) : [];
 const selectedIndex = Math.min(activeIndex, Math.max(0, options.length - 1));
 useEffect(() => { setActiveIndex(0); }, [signature]);
 useLayoutEffect(() => { const field = textarea.current; if (field) { field.style.height = 'auto'; field.style.height = `${Math.min(field.scrollHeight + 2, 200)}px`; } }, [message, textarea]);
 useLayoutEffect(() => {
  const option = list.current?.children[selectedIndex] as HTMLElement | undefined;
  if (!pickerOpen || !list.current || !option) return;
  if (option.offsetTop < list.current.scrollTop) list.current.scrollTop = option.offsetTop;
  else if (option.offsetTop + option.offsetHeight > list.current.scrollTop + list.current.clientHeight) list.current.scrollTop = option.offsetTop + option.offsetHeight - list.current.clientHeight;
 }, [pickerOpen, selectedIndex, signature]);
 const updateSelection = (input: HTMLTextAreaElement) => setCaret(input.selectionStart === input.selectionEnd ? input.selectionStart : null);
 const chooseSkill = (name: string) => {
  if (!token) return;
  // Replace only the token at the caret, including any partial name after it.
  const tail = /^[^\s]*/.exec(message.slice(token.end))?.[0].length || 0;
  const suffix = message.slice(token.end + tail);
  const insertion = `/skill:${name}${suffix.startsWith(' ') ? '' : ' '}`;
  const next = message.slice(0, token.start) + insertion + suffix;
  if (next.length > 64000) return;
  const nextCaret = token.start + insertion.length + (suffix.startsWith(' ') ? 1 : 0);
  change(next);
  setCaret(nextCaret);
  setDismissed(`${token.start}:${nextCaret}:${name}`);
  const input = textarea.current;
  if (input) { input.value = next; input.focus({preventScroll: true}); input.setSelectionRange(nextCaret, nextCaret); }
 };
 const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
  if (compositionActive.current || event.nativeEvent.isComposing || event.nativeEvent.keyCode === 229) return;
  if (pickerOpen) {
   if (event.key === 'Escape') { event.preventDefault(); event.stopPropagation(); setDismissed(signature); return; }
   if (options.length && (event.key === 'ArrowDown' || event.key === 'ArrowUp')) { event.preventDefault(); setActiveIndex((selectedIndex + (event.key === 'ArrowDown' ? 1 : -1) + options.length) % options.length); return; }
   if (options.length && !event.shiftKey && (event.key === 'Tab' || (event.key === 'Enter' && !mobile))) { event.preventDefault(); chooseSkill(options[selectedIndex].name); return; }
  }
  if (event.key === 'Enter' && !event.shiftKey && !mobile) { event.preventDefault(); if (!event.repeat) event.currentTarget.form?.requestSubmit(); }
 };
 const placeholder = mode === 'steer' ? 'Guide the current run…' : mode === 'queue' ? 'Add a message for the next turn…' : planMode ? 'Describe what to plan…' : 'Message your agent…';
 return <form className="agent-composer" onSubmit={event => { event.preventDefault(); submit(); }}>
  <ErrorNotice message={error}/>
  {providerIssue && <p className="agent-composer-guidance" role="status">{providerIssue} {switchProvider && <button type="button" className="primary" disabled={busy || sending} onClick={switchProvider.run}>Switch to {switchProvider.name}</button>} <Link to={settingsPath}>Open session settings</Link></p>}
  <div className="agent-composer-box">
   <label className="sr-only" htmlFor="agent-input">Message the agent</label>
   <div className="agent-composer-input">
    <textarea id="agent-input" ref={textarea} rows={2} required maxLength={64000} value={message} readOnly={sending} placeholder={placeholder}
     role="combobox" aria-autocomplete="list" aria-haspopup="listbox" aria-expanded={pickerOpen} aria-controls={pickerOpen ? listId : undefined} aria-activedescendant={pickerOpen && options.length ? `${listId}-${selectedIndex}` : undefined} aria-multiline="true" aria-describedby="agent-composer-hint"
     onCompositionStart={() => { compositionActive.current = true; setComposing(true); }} onCompositionEnd={event => { compositionActive.current = false; setComposing(false); updateSelection(event.currentTarget); }}
     onChange={event => { change(event.target.value); setDismissed(null); updateSelection(event.target); }} onSelect={event => updateSelection(event.currentTarget)}
     onFocus={event => { setFocused(true); updateSelection(event.currentTarget); }} onBlur={() => setFocused(false)} onKeyDown={onKeyDown}/>
    {pickerOpen && <div className="agent-skill-picker">
     <div className="agent-skill-picker-title">Invoke a skill</div>
     <ul ref={list} id={listId} role="listbox" aria-label="Skills">{options.map((skill, index) => <li key={`${skill.source}:${skill.name}`} id={`${listId}-${index}`} role="option" aria-selected={selectedIndex === index} onPointerDown={event => event.preventDefault()} onClick={() => chooseSkill(skill.name)} onPointerMove={() => setActiveIndex(index)}><strong>{skill.name}</strong><small>{skill.source === 'repository' ? 'repo' : skill.owner_name || 'account'}</small>{skill.description && <span>{skill.description}</span>}</li>)}</ul>
     {!options.length && <p className="agent-skill-picker-empty" role="status">{skills.loading ? 'Loading skills…' : skills.error || 'No matching skills'}</p>}
    </div>}
   </div>
   <div className="agent-composer-controls"><label className="agent-mode-control"><span className="sr-only">Input mode</span><select aria-label="Input mode" value={mode} disabled={busy || sending} onChange={event => setMode(event.target.value)}>{!runActive && <option value="turn">New turn</option>}<option value="queue">Queue for next turn</option>{runActive && <option value="steer">Steer current run</option>}</select></label><button className="primary agent-send" type="submit" disabled={sendDisabled}>{sending ? 'Sending…' : mode === 'steer' ? 'Send steering' : mode === 'queue' ? 'Queue message' : 'Send message'}<span aria-hidden="true">↑</span></button></div>
  </div>
  <div className="agent-composer-footer"><p id="agent-composer-hint"><span className="agent-desktop-input-hint">Enter to send · Shift+Enter for a new line</span><span className="agent-touch-input-hint">Enter for a new line · Use the send button to send</span><span> · /skill: to invoke a skill</span></p><span className="agent-composer-links"><Link className="agent-composer-link agent-composer-model" to={settingsPath} title="Model · change it in session settings">{model||'Loading model…'}</Link><Link className="agent-composer-link" to={settingsPath}>Costs &amp; remote execution</Link></span></div>
  {modelSaveHint && <p className="agent-model-save-hint">Your selected model will be saved when you send.</p>}
  {planUsage && <PlanUsage/>}
 </form>;
}
