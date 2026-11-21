import { useEffect, useId, useLayoutEffect, useRef, useState, type KeyboardEvent } from 'react';
import type { z } from 'zod';
import { memberSchema, type ChatMessage } from './models';
import { useMobileNavigation, useProjectScope } from './state';
import { serverOrigin } from './transport';
import './ChatComposer.css';

interface ChatComposerProps {
  channelId: string;
  channelName: string;
  members: z.infer<typeof memberSchema>[];
  reply?: ChatMessage;
  onCancelReply: () => void;
  onSubmit: (body: string, replyTo?: string) => void;
  onTyping: () => void;
}

// Memory only: drafts survive temporary unmounts, never cross server/account/project/channel boundaries,
// and disappear on page reload. Updating here on input also covers immediate channel changes.
const drafts = new Map<string, string>();
const maxLength = 32000;

export function ChatComposer(props: ChatComposerProps) {
  const {projectId,me}=useProjectScope();
  const draftKey = JSON.stringify([serverOrigin(), projectId, me.user.id, props.channelId]);
  return <ChannelComposer key={draftKey} {...props} draftKey={draftKey} />;
}

function ChannelComposer({ channelId, channelName, members, reply, onCancelReply, onSubmit, onTyping, draftKey }: ChatComposerProps & { draftKey: string }) {
  const mobile = useMobileNavigation();
  const [body, setBody] = useState(() => drafts.get(draftKey) || '');
  const [caret, setCaret] = useState<number | null>(null);
  const [focused, setFocused] = useState(false);
  const [composing, setComposing] = useState(false);
  const [dismissed, setDismissed] = useState<string | null>(null);
  const [activeIndex, setActiveIndex] = useState(0);
  const textarea = useRef<HTMLTextAreaElement>(null);
  const compositionActive = useRef(false);
  const listId = useId();
  const hintId = useId();
  const activeReply = reply?.channel_id === channelId ? reply : undefined;
  const match = caret === null ? null : /(?:^|[\s(])@([^\s@]*)$/.exec(body.slice(0, caret));
  const mentionList = useRef<HTMLUListElement>(null);
  const mention = match && caret !== null ? { start: caret - match[1].length - 1, query: match[1], end: caret } : null;
  const signature = mention ? `${mention.start}:${mention.end}:${mention.query}` : null;
  const pickerOpen = focused && !composing && mention !== null && signature !== dismissed;
  const options = pickerOpen ? members.map(member => ({
    id: member.id,
    name: member.display_name || member.email || member.user_id,
  })).filter(member => member.name.toLocaleLowerCase().includes(mention!.query.toLocaleLowerCase())).slice(0, 8) : [];
  const selectedIndex = Math.min(activeIndex, Math.max(0, options.length - 1));

  useEffect(() => { setActiveIndex(0); }, [signature]);

  useLayoutEffect(() => {
    const input = textarea.current;
    if (!input) return;
    input.style.height = 'auto';
    input.style.height = `${input.scrollHeight + 2}px`;
  }, [body]);
  useLayoutEffect(() => {
    const list = mentionList.current;
    const option = list?.children[selectedIndex] as HTMLElement | undefined;
    if (!pickerOpen || !list || !option) return;
    if (option.offsetTop < list.scrollTop) list.scrollTop = option.offsetTop;
    else if (option.offsetTop + option.offsetHeight > list.scrollTop + list.clientHeight) list.scrollTop = option.offsetTop + option.offsetHeight - list.clientHeight;
  }, [pickerOpen, selectedIndex, signature]);


  useLayoutEffect(() => {
    if (!activeReply) return;
    const input = textarea.current;
    if (!input) return;
    input.focus({ preventScroll: true });
    input.setSelectionRange(input.value.length, input.value.length);
    setCaret(input.value.length);
  }, [activeReply?.id]);

  const updateBody = (value: string) => {
    if (value) drafts.set(draftKey, value);
    else drafts.delete(draftKey);
    setBody(value);
    setDismissed(null);
  };

  const updateSelection = (input: HTMLTextAreaElement) => {
    setCaret(input.selectionStart === input.selectionEnd ? input.selectionStart : null);
  };

  const chooseMember = (name: string) => {
    if (!mention) return;
    // Replace the token at the caret, not surrounding text or an unrelated later @mention.
    const tokenTail = /^[^\s@]*/.exec(body.slice(mention.end))?.[0].length || 0;
    const suffix = body.slice(mention.end + tokenTail);
    const insertion = `@${name}${suffix.startsWith(' ') ? '' : ' '}`;
    const nextBody = body.slice(0, mention.start) + insertion + suffix;
    if (nextBody.length > maxLength) return;
    const nextCaret = mention.start + insertion.length + (suffix.startsWith(' ') ? 1 : 0);
    updateBody(nextBody);
    setCaret(nextCaret);
    setDismissed(`${mention.start}:${nextCaret}:${name}`);
    onTyping();
    // Apply the controlled value before restoring selection, including touch selection.
    const input = textarea.current;
    if (input) {
      input.value = nextBody;
      input.focus({ preventScroll: true });
      input.setSelectionRange(nextCaret, nextCaret);
    }
  };

  const submit = () => {
    if (!body.trim() || compositionActive.current) return;
    onSubmit(body, activeReply?.id);
    updateBody('');
    setCaret(0);
    textarea.current?.focus({ preventScroll: true });
  };

  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (compositionActive.current || event.nativeEvent.isComposing || event.nativeEvent.keyCode === 229) return;
    if (pickerOpen) {
      if (event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        setDismissed(signature);
        return;
      }
      if (options.length && (event.key === 'ArrowDown' || event.key === 'ArrowUp')) {
        event.preventDefault();
        setActiveIndex((selectedIndex + (event.key === 'ArrowDown' ? 1 : -1) + options.length) % options.length);
        return;
      }
      if (options.length && !event.shiftKey && (event.key === 'Tab' || (event.key === 'Enter' && !mobile))) {
        event.preventDefault();
        chooseMember(options[selectedIndex].name);
        return;
      }
    }
    if (event.key === 'Enter' && !event.shiftKey && !mobile) {
      event.preventDefault();
      submit();
    }
  };

  return <form className="chat-composer" onSubmit={event => { event.preventDefault(); submit(); }}>
    {activeReply && <div className="chat-composer-reply">
      <div><strong>Replying to {activeReply.author_name}</strong><p>{activeReply.deleted_at ? 'This message was deleted.' : activeReply.body.slice(0, 160)}</p></div>
      <button type="button" onClick={() => { onCancelReply(); textarea.current?.focus({ preventScroll: true }); }}>Cancel reply</button>
    </div>}
    <div className="chat-composer-input-wrap">
      <label className="sr-only" htmlFor="message">Message #{channelName}</label>
      <textarea
        ref={textarea}
        id="message"
        rows={1}
        required
        maxLength={maxLength}
        value={body}
        placeholder={`Message #${channelName}…`}
        role="combobox"
        aria-autocomplete="list"
        aria-haspopup="listbox"
        aria-expanded={pickerOpen}
        aria-controls={pickerOpen ? listId : undefined}
        aria-activedescendant={pickerOpen && options.length ? `${listId}-${selectedIndex}` : undefined}
        aria-describedby={hintId}
        aria-multiline="true"
        onChange={event => { updateBody(event.target.value); updateSelection(event.target); onTyping(); }}
        onSelect={event => updateSelection(event.currentTarget)}
        onFocus={event => { setFocused(true); updateSelection(event.currentTarget); }}
        onBlur={() => setFocused(false)}
        onCompositionStart={() => { compositionActive.current = true; setComposing(true); }}
        onCompositionEnd={event => { compositionActive.current = false; setComposing(false); updateSelection(event.currentTarget); }}
        onKeyDown={onKeyDown}
      />
      {pickerOpen && <div className="chat-composer-mentions">
        <div className="chat-composer-mentions-title">Mention a teammate</div>
        <ul ref={mentionList} id={listId} role="listbox" aria-label="Teammates">
          {options.map((member, index) => <li
            key={member.id}
            id={`${listId}-${index}`}
            role="option"
            aria-selected={selectedIndex === index}
            onPointerDown={event => event.preventDefault()}
            onClick={() => chooseMember(member.name)}
            onPointerMove={() => setActiveIndex(index)}
          >{member.name}</li>)}
        </ul>
        {!options.length && <p className="chat-composer-no-mentions" role="status">No matching teammates</p>}
      </div>}
    </div>
    <div className="chat-composer-footer">
      <p id={hintId}><span className="chat-desktop-input-hint">Enter to send · Shift+Enter for a new line</span><span className="chat-touch-input-hint">Enter for a new line · Tap Send message to send</span><span> · @ to mention</span><br /><span>Team chat does not run the agent.</span></p>
      <button className="chat-composer-send" type="submit" disabled={!body.trim()}>Send message</button>
    </div>
  </form>;
}
