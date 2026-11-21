import { useEffect, useRef, useState } from 'react';
import { Link } from 'react-router-dom';
import { z } from 'zod';
import { channelListSchema, date, messageSchema, type ChatMessage } from './models';
import { useDialogFocus, useMobileNavigation, useProjectScope } from './state';
import { api, errorText } from './transport';
import './ChatNavigation.css';

type Channels = z.infer<typeof channelListSchema>['channels'];

interface ChatNavigationProps {
  channels: Channels;
  channelId?: string;
  error?: string;
  hasMore: boolean;
  busy: boolean;
  loading: boolean;
  onLoadMore: () => void;
  onCreate: (name: string) => Promise<void>;
  onNewSession: () => void;
  open: boolean;
  onClose: () => void;
}


export function ChatNavigation({ channels, channelId, error, hasMore, busy, loading, onLoadMore, onCreate, onNewSession, open, onClose }: ChatNavigationProps) {
  const {projectId,canWrite}=useProjectScope();
  const mobile = useMobileNavigation();
  const panel = useDialogFocus(mobile && open, onClose, 'chat-channels-toggle');
  const [creating, setCreating] = useState(false);
  const [name, setName] = useState('');
  const [saving, setSaving] = useState(false);
  const [createError, setCreateError] = useState('');
  const createInput = useRef<HTMLInputElement>(null);
  const createToggle = useRef<HTMLButtonElement>(null);
  useEffect(() => { if (!mobile && open) onClose(); }, [mobile,open,onClose]);
  useEffect(() => {
    if (creating && (!mobile || open)) createInput.current?.focus();
  }, [creating, mobile, open]);
  const closeDrawer = () => { if (mobile) onClose(); };
  const disabled = busy || saving;

  return <>
    {open && <div className="chat-nav-backdrop" aria-hidden="true" onClick={onClose} />}
    <aside
      id="chat-channel-navigation"
      className={`chat-navigation${open ? ' chat-navigation-open' : ''}`}
      ref={panel}
      role={mobile && open ? 'dialog' : undefined}
      aria-modal={mobile && open ? true : undefined}
      aria-labelledby="chat-navigation-title"
      tabIndex={-1}
    >
      <header className="chat-navigation-heading">
        <h2 id="chat-navigation-title">Channels</h2>
        <div className="chat-navigation-controls">
          {canWrite && <button ref={createToggle} className="chat-navigation-icon" type="button" aria-label={creating ? 'Cancel new channel' : 'Create a channel'} aria-expanded={creating} aria-controls="chat-create-channel" disabled={disabled} onClick={() => { setCreating(value => !value); setCreateError(''); }}><span aria-hidden="true">{creating ? '−' : '+'}</span></button>}
          <button className="chat-navigation-close" type="button" onClick={onClose} aria-label="Close channels">×</button>
        </div>
      </header>
      {error && <p className="chat-navigation-error" role="alert">{error}</p>}
      {canWrite && creating && <form id="chat-create-channel" className="chat-create-channel" onSubmit={event => {
        event.preventDefault();
        if (!name.trim() || disabled) return;
        setSaving(true);
        setCreateError('');
        void onCreate(name.trim()).then(() => {
          setName('');
          setCreating(false);
          createToggle.current?.focus();
          closeDrawer();
        }).catch(reason => setCreateError(errorText(reason))).finally(() => setSaving(false));
      }}>
        <label htmlFor="chat-channel-name">Channel name</label>
        <input ref={createInput} id="chat-channel-name" value={name} onChange={event => setName(event.target.value)} required maxLength={80} placeholder="project-discussion" disabled={saving} />
        {createError && <p className="chat-navigation-error" role="alert">{createError}</p>}
        <button type="submit" disabled={disabled || !name.trim()}>{saving ? 'Creating…' : 'Create channel'}</button>
      </form>}
      <nav className="chat-channel-directory" aria-label="Chat channels">
        <section className="chat-channel-group" aria-label="Channels">
          {loading&&<p className="chat-channel-group-empty" role="status">Loading channels…</p>}
          {!loading&&!error&&channels.length === 0 && <p className="chat-channel-group-empty">No channels yet.</p>}
          <ul>{channels.map(channel => <li key={channel.id}>
            <Link className={`chat-channel-link${channel.id === channelId ? ' chat-channel-selected' : ''}`} aria-current={channel.id === channelId ? 'page' : undefined} to={`/projects/${projectId}/chat/${channel.id}`} onClick={closeDrawer}>
              <span className="chat-channel-hash" aria-hidden="true">#</span>
              <span className="chat-channel-name">{channel.name}</span>
              {Number(channel.unread_count) > 0 && <span className="chat-channel-unread" aria-label={`${channel.unread_count} unread messages`}>{channel.unread_count}</span>}
            </Link>
          </li>)}</ul>
        </section>
      </nav>
      {hasMore && <button className="chat-navigation-more" type="button" disabled={disabled} onClick={onLoadMore}>{busy ? 'Loading channels…' : 'Load more channels'}</button>}
      {canWrite && <footer className="chat-navigation-footer"><button type="button" disabled={disabled} onClick={() => { onNewSession(); closeDrawer(); }}>New session <span aria-hidden="true">↗</span></button></footer>}
    </aside>
  </>;
}

interface ChatSearchProps {
  channels: Channels;
  onJump: (message: ChatMessage) => void;
  onClose: () => void;
}

const searchResultsSchema = z.array(messageSchema);

export function ChatSearch({ channels, onJump, onClose }: ChatSearchProps) {
  const { base } = useProjectScope();
  const panel = useDialogFocus(true, onClose, 'chat-search-toggle', 'chat-search-query');
  const [query, setQuery] = useState('');
  const [searchedQuery, setSearchedQuery] = useState('');
  const [results, setResults] = useState<ChatMessage[] | null>(null);
  const [hasMore, setHasMore] = useState(false);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState('');
  const generation = useRef(0);
  const request = useRef<AbortController | null>(null);

  useEffect(() => {
    generation.current++;
    request.current?.abort();
    setQuery('');
    setSearchedQuery('');
    setResults(null);
    setHasMore(false);
    setLoading(false);
    setError('');
    return () => { generation.current++; request.current?.abort(); };
  }, [base]);

  const search = async (append = false) => {
    const term = append ? searchedQuery : query.trim();
    if (!term) return;
    request.current?.abort();
    const controller = new AbortController();
    request.current = controller;
    const current = ++generation.current;
    const before = append ? results?.at(-1)?.id : undefined;
    setLoading(true);
    setError('');
    if (!append) {
      setResults(null);
      setHasMore(false);
      setSearchedQuery(term);
    }
    try {
      const page = await api(`${base}/chat/search?q=${encodeURIComponent(term)}${before ? `&before=${encodeURIComponent(before)}` : ''}&limit=50`, 'GET', undefined, controller.signal, searchResultsSchema);
      if (controller.signal.aborted || generation.current !== current) return;
      setResults(previous => append ? [...new Map([...(previous || []), ...page].map(message => [message.id, message])).values()] : page);
      setHasMore(page.length >= 50);
    } catch (reason) {
      if (!controller.signal.aborted && generation.current === current) setError(errorText(reason));
    } finally {
      if (generation.current === current) setLoading(false);
    }
  };

  return <div className="chat-search-backdrop" onClick={event => { if (event.target === event.currentTarget) onClose(); }}>
    <section className="chat-search-panel" ref={panel} role="dialog" aria-modal="true" aria-labelledby="chat-search-title" aria-describedby="chat-search-scope" tabIndex={-1}>
      <header className="chat-search-heading">
        <div><h2 id="chat-search-title">Search conversations</h2><p id="chat-search-scope">Search messages across all channels in this project.</p></div>
        <button type="button" onClick={onClose} aria-label="Close search">×</button>
      </header>
      <form className="chat-search-form" role="search" onSubmit={event => { event.preventDefault(); void search(); }}>
        <label className="sr-only" htmlFor="chat-search-query">Search all project messages</label>
        <input id="chat-search-query" type="search" value={query} placeholder="Find a message…" required maxLength={500} onChange={event => {
          generation.current++;
          request.current?.abort();
          setQuery(event.target.value);
          setSearchedQuery('');
          setResults(null);
          setHasMore(false);
          setLoading(false);
          setError('');
        }} />
        <button type="submit" disabled={loading || !query.trim()}>Search</button>
      </form>
      <div className="chat-search-results" aria-busy={loading}>
        {error && <p className="chat-navigation-error" role="alert">{error}</p>}
        {loading && <p className="chat-search-status" role="status">{results ? 'Loading more results…' : 'Searching all channels…'}</p>}
        {!loading && results === null && !error && <p className="chat-search-empty">Find decisions, updates, and earlier conversations without leaving your place in the channel.</p>}
        {results !== null && <p className="chat-search-status" role="status">{results.length === 0 ? `No messages found for “${searchedQuery}”.` : `${results.length} ${results.length === 1 ? 'result' : 'results'} shown for “${searchedQuery}”`}</p>}
        {results && <ol className="chat-search-result-list">
          {results.map(message => {
            const channel = channels.find(item => item.id === message.channel_id);
            return <li key={message.id}><article className="chat-search-result">
              <div className="chat-search-result-context">{channel ? `# ${channel.name}` : `Channel ${message.channel_id}`}{channel?.project_id && <span>Project channel</span>}</div>
              <header><strong>{message.author_name}</strong><time dateTime={message.created_at}>{date(message.created_at)}</time></header>
              <p className={message.deleted_at ? 'chat-search-deleted' : undefined}>{message.deleted_at ? 'This message was deleted.' : message.body}</p>
              <button type="button" onClick={() => { onJump(message); onClose(); }}>Open conversation <span aria-hidden="true">→</span></button>
            </article></li>;
          })}
        </ol>}
        {hasMore && <button className="chat-search-more" type="button" disabled={loading} onClick={() => void search(true)}>{loading ? 'Loading…' : 'Load more results'}</button>}
        {!loading && error && results === null && <button type="button" onClick={() => void search()}>Try search again</button>}
      </div>
    </section>
  </div>;
}
