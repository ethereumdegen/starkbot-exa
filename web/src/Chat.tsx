import { Fragment, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Link, useLocation, useParams } from 'react-router-dom';
import { z } from 'zod';
import { api, ApiError, errorText, INSTANCE, serverOrigin, uuid } from './transport';
import { boardListSchema, boardSnapshot, channelListSchema, channelSnapshot, date, memberSchema, messageSchema, sessionSchema, type ChatMessage } from './models';
import { API, ErrorNotice, instanceEvents, Loading, useAction, useMobileNavigation, useMountedNavigate, useResource, useWorkspace } from './state';
import { BotSelect } from './Bots';
import { ChatComposer } from './ChatComposer';
import { ChatNavigation, ChatSearch } from './ChatNavigation';
import './Chat.css';

const boardsSchema = boardListSchema;
const sessionsSchema = z.array(sessionSchema);
const membersSchema = z.array(memberSchema);
const historySchema = z.object({messages:z.array(messageSchema),has_more:z.boolean().optional(),next_before:z.string().nullish(),cursor:z.string()});
const clock = new Intl.DateTimeFormat(undefined, {hour:'numeric',minute:'2-digit'});
const calendar = new Intl.DateTimeFormat(undefined, {weekday:'long',month:'short',day:'numeric',year:'numeric'});
interface Pending {id:string;body:string;reply_to?:string;state:'sending'|'failed';error?:string}
type Member = z.infer<typeof memberSchema>;

function mergeMessages(previous:ChatMessage[], incoming:ChatMessage[]) {
  const map = new Map(previous.map(message => [message.id, message]));
  for (const message of incoming) {
    if ((map.get(message.id)?.version || 0) <= message.version) map.set(message.id, message);
  }
  return [...map.values()].sort((a,b) => BigInt(a.position) < BigInt(b.position) ? -1 : BigInt(a.position) > BigInt(b.position) ? 1 : 0);
}
function initials(name:string) { return name.trim().split(/\s+/).slice(0,2).map(part => part[0]).join('').toUpperCase() || '?'; }

const retainedSends = new Map<string, Record<string, Pending[]>>();

export function ChatPage() {
  const {command,canWrite,me}=useWorkspace();
  const sendScope = JSON.stringify([serverOrigin(),me.user.id]);
  const {channelId} = useParams();
  const navigate = useMountedNavigate();const location=useLocation();
  const members = useResource(`${API}/members`, membersSchema);
  const channels = useResource(`${API}/channels?limit=100`, channelListSchema, 'instance', INSTANCE, 'channels', instanceEvents.channels);
  const [starting,setStarting] = useState<{message?:ChatMessage}>();
  const [drawer,setDrawer] = useState(false);
  const [search,setSearch] = useState(false);
  const [activeChannel,setActiveChannel]=useState<z.infer<typeof channelSnapshot>['channel']>();
  const directory=channels.data?.channels||[];
  const visibleChannels=activeChannel&&activeChannel.id===channelId&&!directory.some(channel=>channel.id===channelId)?[activeChannel,...directory]:directory;
  // Memory only, like composer drafts: retained sends survive leaving Chat for Tasks or
  // Agent Chat, never cross server/account, and disappear on reload. The store is
  // authoritative because a send can still settle after this page unmounts.
  const [pending,setPending] = useState<Record<string,Pending[]>>(() => retainedSends.get(sendScope) || {});
  useEffect(() => { setPending(retainedSends.get(sendScope) || {}); }, [sendScope]);
  const updatePending = useCallback((channel:string, update:(values:Pending[]) => Pending[]) => {
    const current = retainedSends.get(sendScope) || {};
    const next = {...current,[channel]:update(current[channel] || [])};
    if (!next[channel].length) delete next[channel];
    if (Object.keys(next).length) retainedSends.set(sendScope,next); else retainedSends.delete(sendScope);
    setPending(next);
  }, [sendScope]);
  const action = useAction();
  const general = (directory.find(channel => channel.is_default) || directory[0])?.id;
  useEffect(() => {
    if (!channelId && general) navigate({pathname:`/chat/${general}`,search:location.search,hash:location.hash}, {replace:true});
  }, [channelId,general,navigate,location.search,location.hash]);
  const newSession = async (botId:string, message?:ChatMessage) => {
    const name = visibleChannels.find(channel => channel.id === message?.channel_id)?.name || 'chat';
    const state = message ? {context:`From #${name}, ${message.author_name}:\n${message.body}`,chatMessage:message.id} : undefined;
    const created = await api(`${API}/bots/${botId}/sessions`,'POST',{},undefined,sessionSchema);
    navigate(`/bots/${created.bot_id}/agent/${created.id}`, {state});
  };
  return <main className="workspace chat-workspace">
    <ChatNavigation channels={visibleChannels} channelId={channelId}
      error={channels.error || action.error} hasMore={channels.hasMore} busy={action.busy} loading={channels.loading}
      onLoadMore={() => void action.run(channels.loadMore)}
      onNewSession={() => setStarting({})}
      onCreate={async name => {
        const result = await command('channel.create', INSTANCE, {name});
        await channels.refresh();
        if (result.channel) navigate(`/chat/${result.channel.id}`);
      }} open={drawer} onClose={() => setDrawer(false)}/>
    {channelId ? <ChatRoom key={channelId} channelId={channelId} members={members.data || []} onChannel={setActiveChannel}
      pending={pending[channelId] || []}
      setPending={update => updatePending(channelId,update)}
      paused={drawer || search} channelsOpen={drawer} onChannels={() => setDrawer(true)} onSearch={() => setSearch(true)}
      onRead={() => void channels.refresh().catch(() => {})}
      onAgent={message => setStarting({message})}/>
      : <section className="chat-main"><header className="chat-header">
        <button id="chat-channels-toggle" className="chat-mobile-channels" aria-controls="chat-channel-navigation" aria-expanded={drawer} onClick={() => setDrawer(true)}>Channels</button>
        <div className="chat-heading"><h1>Team chat</h1><p>A shared room for your team.</p></div>
      </header><div className="empty"><h1>Start a conversation</h1><p>{canWrite ? 'Choose a channel, or use + to create one.' : 'Choose a channel to read the conversation.'}</p><Loading loading={channels.loading}/></div></section>}
    {search && <ChatSearch channels={visibleChannels} onClose={() => setSearch(false)}
      onJump={message => {
        setSearch(false);
        navigate(`/chat/${message.channel_id}#message-${message.id}`);
      }}/>}
    {starting && <NewSessionDialog message={starting.message} error={action.error} busy={action.busy} close={() => { setStarting(undefined); action.setError(''); }} start={botId => void action.run(() => newSession(botId, starting.message))}/>}
  </main>;
}

function ChatRoom({channelId,members,pending,setPending,paused,channelsOpen,onChannels,onSearch,onRead,onAgent,onChannel}:{
  channelId:string;members:Member[];pending:Pending[];setPending:(update:(values:Pending[])=>Pending[])=>void;
  paused:boolean;channelsOpen:boolean;onChannels:()=>void;onSearch:()=>void;onRead:()=>void;onAgent:(message:ChatMessage)=>void;onChannel:(channel:z.infer<typeof channelSnapshot>['channel'])=>void;
}) {
  const {realtime,command,canWrite,me,admin}=useWorkspace();
  const mobile = useMobileNavigation();
  const location = useLocation();
  const channel = useResource(`${API}/channels/${channelId}`, channelSnapshot, 'channel', channelId);
  useEffect(()=>{if(channel.data)onChannel(channel.data.channel);},[channel.data,onChannel]);
  const [history,setHistory] = useState<ChatMessage[]>([]);
  const [hasMore,setHasMore] = useState(false);
  const [loadingHistory,setLoadingHistory] = useState(false);
  const [ready,setReady] = useState(false);
  const [unreadId,setUnreadId] = useState<string>();
  const [initialAttempt,setInitialAttempt] = useState(0);
  const [locating,setLocating] = useState(!!location.hash);
  const [reply,setReply] = useState<ChatMessage>();
  const [editing,setEditing] = useState<ChatMessage>();
  const [editBody,setEditBody] = useState('');
  const [linking,setLinking] = useState<ChatMessage>();
  const [presence,setPresence] = useState<Record<string,{until:number;typingUntil:number}>>({});
  const [atBottom,setAtBottom] = useState(true);
  const [copyStatus,setCopyStatus] = useState('');
  const action = useAction();
  const viewport = useRef<HTMLDivElement>(null);
  const content = useRef<HTMLDivElement>(null);
  const initialized = useRef(false);
  const positioned = useRef(false);
  const follow = useRef(true);
  const anchor = useRef<{id:string;offset:number} | undefined>(undefined);
  const jumpTarget = useRef<string | undefined>(undefined);
  const readPosition = useRef('0');
  const reading = useRef(false);
  const typingAt = useRef(0);
  const snapshot = channel.data;
  const messages = useMemo(() => mergeMessages(history, snapshot?.messages || []), [history,snapshot]);
  const messageMap = useMemo(() => new Map(messages.map(message => [message.id,message])), [messages]);
  const blocked = paused || locating || !!editing || !!linking;
  const latestOnRead = useRef(onRead);
  latestOnRead.current = onRead;

  useEffect(() => {
    const messageId = editing?.id || linking?.id;
    if (!messageId) return;
    const dialog = viewport.current?.closest('.chat-main')?.querySelector<HTMLElement>('[role=dialog]');
    if (!dialog) return;
    const controls = () => [...dialog.querySelectorAll<HTMLElement>('button:not(:disabled),input,textarea,select,a[href]')].filter(element => element.getClientRects().length);
    controls()[0]?.focus({preventScroll:true});
    const keys = (event:KeyboardEvent) => {
      if (event.key === 'Escape') { event.preventDefault(); setEditing(undefined); setLinking(undefined); }
      if (event.key === 'Tab') {
        const items = controls();
        const first = items[0], last = items.at(-1);
        if (event.shiftKey && document.activeElement === first) { event.preventDefault(); last?.focus(); }
        else if (!event.shiftKey && document.activeElement === last) { event.preventDefault(); first?.focus(); }
      }
    };
    const focus = (event:FocusEvent) => {
      if (event.target instanceof Node && !dialog.contains(event.target)) controls()[0]?.focus({preventScroll:true});
    };
    document.addEventListener('keydown',keys);
    document.addEventListener('focusin',focus);
    return () => {
      document.removeEventListener('keydown',keys);
      document.removeEventListener('focusin',focus);
      document.getElementById(`message-${messageId}`)?.querySelector<HTMLButtonElement>('.chat-more-toggle')?.focus({preventScroll:true});
    };
  }, [editing?.id,linking?.id]);

  // The tail snapshot may start after the first unread message. Page back before
  // positioning, so opening a busy room doesn't silently skip unread history.
  useEffect(() => {
    if (!snapshot || initialized.current) return;
    const abort = new AbortController();
    let live = true;
    const initialize = async () => {
      let loaded = snapshot.messages;
      let more = snapshot.has_more ?? loaded.length >= 50;
      const read = snapshot.channel.read_position || '0';
      while (more && loaded.length && BigInt(loaded[0].position) > BigInt(read)) {
        const page = await api(`${API}/channels/${channelId}/messages?before=${loaded[0].position}`, 'GET', undefined, abort.signal, historySchema);
        if (!live) return;
        loaded = mergeMessages(page.messages, loaded);
        more = page.has_more ?? page.messages.length >= 50;
        if (!page.messages.length) break;
      }
      if (!live) return;
      initialized.current = true;
      readPosition.current = read;
      const firstUnread = loaded.find(message => BigInt(message.position) > BigInt(read) && message.author_id !== me.user.id && !message.deleted_at);
      setUnreadId(firstUnread?.id);
      setHistory(current => mergeMessages(loaded,current));
      setHasMore(more);
      setReady(true);
    };
    void initialize().catch(reason => { if (live) action.setError(errorText(reason)); });
    return () => { live = false; abort.abort(); };
  }, [snapshot?.channel.id,initialAttempt,channelId,me.user.id]);

  useEffect(() => {
    if (snapshot && initialized.current) setHistory(current => mergeMessages(current,snapshot.messages));
  }, [snapshot]);

  useEffect(() => {
    if (!ready || unreadId || follow.current) return;
    const firstUnread = messages.find(message => BigInt(message.position) > BigInt(readPosition.current) && message.author_id !== me.user.id && !message.deleted_at);
    if (firstUnread) setUnreadId(firstUnread.id);
  }, [messages,ready,unreadId,me.user.id]);

  useEffect(() => {
    if (!realtime) return;
    const expire = window.setInterval(() => setPresence(current => Object.fromEntries(Object.entries(current).filter(([,person]) => person.until > Date.now()))), 1500);
    const unsubscribe = realtime.ephemeral(frame => {
      if (frame.resource_id !== channelId) return;
      if (frame.type === 'event') {
        const result = z.object({data:z.object({command_id:z.string().optional(),message:messageSchema.optional()})}).safeParse(frame.event);
        if (result.success) {
          if (result.data.data.message) setHistory(current => mergeMessages(current,[result.data.data.message!]));
          if (result.data.data.command_id) setPending(current => current.filter(item => item.id !== result.data.data.command_id));
        }
      } else if (frame.type === 'presence') {
        const result = z.array(z.object({user_id:z.string(),connections:z.number()})).safeParse(frame.users);
        if (result.success) setPresence(current => Object.fromEntries(result.data.filter(person => person.user_id !== me.user.id).map(person => [person.user_id,{until:Date.now()+45000,typingUntil:current[person.user_id]?.typingUntil || 0}])));
      } else if (frame.type === 'ephemeral' && frame.kind === 'typing' && typeof frame.user_id === 'string' && frame.user_id !== me.user.id) {
        const id = frame.user_id;
        setPresence(current => ({...current,[id]:{until:Date.now()+45000,typingUntil:Date.now()+6000}}));
      }
    });
    return () => { clearInterval(expire); unsubscribe(); };
  }, [realtime,channelId,me.user.id]);

  const updateScroll = useCallback(() => {
    const node = viewport.current;
    if (!node || !positioned.current) return;
    const bottom = node.scrollHeight - node.scrollTop - node.clientHeight < 70;
    follow.current = bottom;
    setAtBottom(bottom);
  }, []);

  useLayoutEffect(() => {
    const node = viewport.current;
    if (!node || !ready) return;
    const find = (id:string) => node.querySelector<HTMLElement>(`#message-${id}`);
    if (jumpTarget.current) {
      const target = find(jumpTarget.current);
      if (target) {
        node.scrollTop += target.getBoundingClientRect().top - node.getBoundingClientRect().top - 20;
        target.classList.remove('chat-target');
        void target.offsetWidth;
        target.classList.add('chat-target');
        target.focus({preventScroll:true});
        jumpTarget.current = undefined;
        positioned.current = true;
      }
    } else if (anchor.current) {
      const target = find(anchor.current.id);
      if (target) node.scrollTop += target.getBoundingClientRect().top - node.getBoundingClientRect().top - anchor.current.offset;
      anchor.current = undefined;
    } else if (!positioned.current) {
      const target = unreadId && find(unreadId);
      if (target) node.scrollTop += target.getBoundingClientRect().top - node.getBoundingClientRect().top - 48;
      else node.scrollTop = node.scrollHeight;
      positioned.current = true;
    } else if (follow.current) node.scrollTop = node.scrollHeight;
    updateScroll();
  }, [ready,messages,pending,unreadId,updateScroll]);

  useEffect(() => {
    const node = viewport.current;
    if (!node || !content.current || !ready) return;
    const main = node.closest<HTMLElement>('.chat-main');
    const composer = main?.querySelector<HTMLElement>('.chat-composer');
    const observer = new ResizeObserver(() => {
      if (follow.current && positioned.current) node.scrollTop = node.scrollHeight;
      updateScroll();
      if (main && document.activeElement?.matches('.chat-composer textarea') && mobile) main.scrollTop = main.scrollHeight;
    });
    observer.observe(node);
    observer.observe(content.current);
    if (main) observer.observe(main);
    if (composer) observer.observe(composer);
    return () => observer.disconnect();
  }, [ready,updateScroll,mobile]);

  useEffect(() => {
    const id = location.hash.replace('#message-','');
    if (!ready) return;
    if (!z.string().uuid().safeParse(id).success) { setLocating(false); return; }
    setLocating(true);
    const abort = new AbortController();
    let live = true;
    const open = async () => {
      if (messageMap.has(id)) {
        jumpTarget.current = id;
        setHistory(current => [...current]);
        return;
      }
      let loaded = messages;
      let more = hasMore;
      while (more && loaded.length && !loaded.some(message => message.id === id)) {
        const page = await api(`${API}/channels/${channelId}/messages?before=${loaded[0].position}`, 'GET', undefined, abort.signal, historySchema);
        if (!live) return;
        loaded = mergeMessages(page.messages,loaded);
        more = page.has_more ?? page.messages.length >= 50;
        if (!page.messages.length) break;
      }
      if (!live) return;
      if (!loaded.some(message => message.id === id)) throw new Error('This message is not available in this channel.');
      jumpTarget.current = id;
      setHistory(current => mergeMessages(current,loaded));
      setHasMore(more);
    };
    void open().catch(reason => { if (live) action.setError(errorText(reason)); }).finally(() => { if (live) setLocating(false); });
    return () => { live = false; abort.abort(); };
  }, [location.hash,location.key,ready,channelId]);

  // Read cursors advance only through messages whose bottom has entered the
  // visible transcript. Hidden tabs, dialogs and offscreen tails aren't reads.
  useEffect(() => {
    const node = viewport.current;
    if (!node || !ready || blocked) return;
    let timer:number | undefined;
    let disposed = false;
    const mark = async () => {
      if (disposed || !positioned.current || document.visibilityState !== 'visible') return;
      if (reading.current) { schedule(); return; }
      const bounds = node.getBoundingClientRect();
      const bottom = Math.min(bounds.bottom, window.visualViewport ? window.visualViewport.offsetTop + window.visualViewport.height : window.innerHeight);
      const top = Math.max(bounds.top,0);
      let position = readPosition.current;
      node.querySelectorAll<HTMLElement>('[data-position]').forEach(element => {
        const box = element.getBoundingClientRect();
        if (box.bottom > top && box.bottom <= bottom + 1 && box.top < bottom && BigInt(element.dataset.position!) > BigInt(position)) position = element.dataset.position!;
      });
      if (position === readPosition.current) return;
      reading.current = true;
      try {
        await command('chat.read',channelId,{position});
        readPosition.current = position;
        if (!disposed) latestOnRead.current();
      } catch (reason) {
        if (!disposed) action.setError(`Could not save your reading position: ${errorText(reason)}`);
      } finally { reading.current = false; }
    };
    const schedule = () => { window.clearTimeout(timer); timer = window.setTimeout(() => void mark(),200); };
    node.addEventListener('scroll',schedule,{passive:true});
    document.addEventListener('visibilitychange',schedule);
    window.addEventListener('resize',schedule);
    const observer = new ResizeObserver(schedule);
    if (content.current) observer.observe(content.current);
    window.visualViewport?.addEventListener('resize',schedule);
    schedule();
    return () => {
      disposed = true;
      window.clearTimeout(timer);
      node.removeEventListener('scroll',schedule);
      document.removeEventListener('visibilitychange',schedule);
      window.removeEventListener('resize',schedule);
      window.visualViewport?.removeEventListener('resize',schedule);
      observer.disconnect();
    };
  }, [ready,blocked,messages,channelId,command]);

  const loadEarlier = async () => {
    if (!messages.length || loadingHistory) return;
    setLoadingHistory(true);
    try {
      const page = await api(`${API}/channels/${channelId}/messages?before=${messages[0].position}`, 'GET', undefined, undefined, historySchema);
      const node = viewport.current;
      const visible = node && [...node.querySelectorAll<HTMLElement>('[data-position]')].find(element => element.getBoundingClientRect().bottom > node.getBoundingClientRect().top);
      if (node && visible) anchor.current = {id:visible.id.replace('message-',''),offset:visible.getBoundingClientRect().top-node.getBoundingClientRect().top};
      follow.current = false;
      setHistory(current => mergeMessages(page.messages,current));
      setHasMore(page.has_more ?? page.messages.length >= 50);
    } finally { setLoadingHistory(false); }
  };
  const send = async (item:Pending) => {
    setPending(current => current.map(value => value.id === item.id ? {...value,state:'sending',error:undefined} : value));
    try {
      const result = await command('chat.send',channelId,{body:item.body,...(item.reply_to ? {reply_to:item.reply_to} : {})},item.id);
      if (result.message) setHistory(current => mergeMessages(current,[result.message!]));
      else await channel.refresh();
      setPending(current => current.filter(value => value.id !== item.id));
    } catch (reason) {
      setPending(current => current.map(value => value.id === item.id ? {...value,state:'failed',error:errorText(reason)} : value));
    }
  };
  const copyLink = async (message:ChatMessage) => {
    await navigator.clipboard.writeText(`${serverOrigin()}/chat/${channelId}#message-${message.id}`);
    setCopyStatus(`Link copied for ${message.author_name}'s message.`);
  };
  const names = Object.keys(presence).map(id => members.find(member => member.id === id)?.display_name || 'Teammate');
  const typing = Object.entries(presence).filter(([,person]) => person.typingUntil > Date.now()).map(([id]) => members.find(member => member.id === id)?.display_name || 'Teammate');
  const unreadBelow = !atBottom ? messages.filter(message => BigInt(message.position) > BigInt(readPosition.current) && message.author_id !== me.user.id && !message.deleted_at).length : 0;
  return <section className="chat-main">
    <header className="chat-header">
      <button id="chat-channels-toggle" className="chat-mobile-channels" aria-controls="chat-channel-navigation" aria-expanded={channelsOpen} onClick={onChannels}>Channels</button>
      <div className="chat-heading"><h1>{snapshot ? `# ${snapshot.channel.name}` : 'Team chat'}</h1>
        <p>{names.length ? names.join(', ') : 'Team conversation'}</p>
      </div>
      <button id="chat-search-toggle" aria-haspopup="dialog" onClick={onSearch}>Search</button>
    </header>
    <ErrorNotice message={action.error || channel.error}/>
    <Loading loading={channel.loading || (!!snapshot && !ready && !action.error)}/>
    {!ready && action.error && <button className="chat-history-button" onClick={() => { action.setError(''); setInitialAttempt(value => value+1); }}>Retry loading conversation</button>}
    <div className="chat-transcript-region">
      <div className="chat-conversation" ref={viewport} role="log" aria-label="Channel messages" aria-live="polite" aria-relevant="additions" aria-busy={!ready} data-ready={ready} onScroll={updateScroll}>
        <div ref={content}>
          {hasMore && <button className="chat-history-button" disabled={loadingHistory} onClick={() => void action.run(loadEarlier)}>{loadingHistory ? 'Loading history…' : 'Load earlier messages'}</button>}
          {ready && messages.length === 0 && <div className="chat-empty-room"><h2>The room is yours.</h2><p>Ask a question, share an update, or say hello.</p></div>}
          {messages.map((message,index) => {
            const previous = messages[index-1];
            const day = !previous || new Date(previous.created_at).toDateString() !== new Date(message.created_at).toDateString();
            const unread = message.id === unreadId;
            const continued = !!previous && !day && !unread && previous.author_id === message.author_id
              && !previous.deleted_at && !message.deleted_at && !message.reply_to
              && new Date(message.created_at).getTime()-new Date(previous.created_at).getTime() < 5*60*1000;
            const parent = message.reply_to ? messageMap.get(message.reply_to) : undefined;
            return <Fragment key={message.id}>
              {day && <div className="chat-day"><time dateTime={message.created_at}>{calendar.format(new Date(message.created_at))}</time></div>}
              {unread && <div className="chat-unread">New messages</div>}
              <article className={`chat-message ${continued ? 'chat-continuation' : ''}`} id={`message-${message.id}`} data-position={message.position} tabIndex={-1} aria-label={`${message.author_name}, ${date(message.created_at)}`}>
                {continued ? <span aria-hidden="true"/> : <span className="chat-avatar" aria-hidden="true">{initials(message.author_name)}</span>}
                <div>
                  {!continued && <div className="chat-message-meta"><strong>{message.author_name}</strong><time dateTime={message.created_at} title={date(message.created_at)}>{clock.format(new Date(message.created_at))}</time></div>}
                  {message.reply_to && <Link className="chat-reply-reference" to={`#message-${message.reply_to}`}>↳ {parent ? `${parent.author_name}: ${parent.deleted_at ? 'Deleted message' : parent.body.slice(0,100)}` : 'View earlier message'}</Link>}
                  <p className={`chat-message-body ${message.deleted_at ? 'chat-deleted' : ''}`}>{message.deleted_at ? 'This message was deleted.' : message.body}{message.edited_at && !message.deleted_at && <span className="chat-edited">edited</span>}</p>
                  <MessageActions message={message} mobile={mobile} canWrite={canWrite} canEdit={message.author_id === me.user.id || admin}
                    onReply={() => setReply(message)} onCopy={() => void action.run(() => copyLink(message))}
                    onEdit={() => { setEditing(message); setEditBody(message.body); }} onLink={() => setLinking(message)}
                    onAgent={() => onAgent(message)} busy={action.busy}
                    onDelete={() => {
                      if (confirm('Delete this message?')) void action.run(async () => {
                        const result = await command('chat.delete',channelId,{message_id:message.id,expected_version:message.version});
                        if (result.message) setHistory(current => mergeMessages(current,[result.message!]));
                        await channel.refresh();
                      });
                    }}/>
                </div>
              </article>
            </Fragment>;
          })}
          {pending.map(item => <article key={item.id} className={`chat-message ${item.state === 'failed' ? 'chat-message-failed' : ''}`}>
            <span className="chat-avatar" aria-hidden="true">{initials(me.user.display_name)}</span><div>
              <div className="chat-message-meta"><strong>{me.user.display_name}</strong></div>
              {item.reply_to && <span className="chat-reply-reference">↳ Reply to {messageMap.get(item.reply_to)?.author_name || 'earlier message'}</span>}
              <p className="chat-message-body">{item.body}</p><div className="chat-pending-controls">
                <span className="chat-message-status" role="status">{item.state === 'sending' ? 'Sending…' : item.error}</span>
                {item.state === 'failed' && <button onClick={() => void send(item)}>Retry same message</button>}
              </div>
            </div>
          </article>)}
        </div>
      </div>
      {!atBottom && ready && <button className="chat-jump" onClick={() => {
        if (viewport.current) { follow.current = true; viewport.current.scrollTop = viewport.current.scrollHeight; updateScroll(); }
      }}>{unreadBelow ? `${unreadBelow} new · Jump to latest ↓` : 'Jump to latest ↓'}</button>}
    </div>
    <div className="chat-typing" role="status">{typing.length ? `${typing.join(', ')} ${typing.length === 1 ? 'is' : 'are'} typing…` : ''}</div>
    {canWrite && snapshot ? <ChatComposer channelId={channelId} channelName={snapshot.channel.name} members={members}
      reply={reply} onCancelReply={() => setReply(undefined)} onSubmit={(body,replyTo) => {
        const item:Pending = {id:uuid(),body,reply_to:replyTo,state:'sending'};
        setPending(current => [...current,item]); setReply(undefined);
        follow.current = true;
        void send(item);
      }} onTyping={() => {
        if (Date.now()-typingAt.current > 2500) {
          typingAt.current = Date.now();
          realtime?.send({type:'typing',stream:'channel',resource_id:channelId,data:{name:me.user.display_name}});
        }
      }}/> : !canWrite && <p className="chat-readonly">You have read-only access to this workspace.</p>}
    <span className="chat-copy-status" role="status">{copyStatus}</span>
    {editing && <div className="modal-backdrop"><section className="modal" role="dialog" aria-modal="true" aria-label="Edit message">
      <h2>Edit message</h2><ErrorNotice message={action.error}/><label>Your draft<textarea autoFocus value={editBody} onChange={event => setEditBody(event.target.value)} maxLength={32000}/></label>
      {messageMap.get(editing.id)?.version !== editing.version && <div className="notice">This message changed. Your draft is preserved. Current version:<p>{messageMap.get(editing.id)?.body}</p>
        <button onClick={() => setEditing(messageMap.get(editing.id))}>Use current revision for reapply</button></div>}
      <button className="primary" disabled={action.busy || !editBody.trim()} onClick={() => void action.run(async () => {
        try {
          const result = await command('chat.edit',channelId,{message_id:editing.id,body:editBody,expected_version:editing.version});
          if (result.message) setHistory(current => mergeMessages(current,[result.message!]));
          await channel.refresh(); setEditing(undefined);
        } catch (reason) {
          if (reason instanceof ApiError) {
            const current = messageSchema.safeParse(reason.detail.current);
            if (current.success) setHistory(values => mergeMessages(values,[current.data]));
          }
          await channel.refresh(); throw reason;
        }
      })}>Save draft</button><button onClick={() => setEditing(undefined)}>Cancel</button>
    </section></div>}
    {linking && <MessageLinks message={linking} close={() => setLinking(undefined)}/>}
  </section>;
}


function MessageActions({message,mobile,canWrite,canEdit,onReply,onCopy,onEdit,onDelete,onLink,onAgent,busy}:{
  message:ChatMessage;mobile:boolean;canWrite:boolean;canEdit:boolean;onReply:()=>void;onCopy:()=>void;
  onEdit:()=>void;onDelete:()=>void;onLink:()=>void;onAgent:()=>void;busy:boolean;
}) {
  const [open,setOpen] = useState(false);
  const host = useRef<HTMLDivElement>(null);
  const toggle = useRef<HTMLButtonElement>(null);
  const menu = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    if (!open || !menu.current || !toggle.current) return;
    const bounds = toggle.current.getBoundingClientRect();
    const panel = menu.current;
    if (mobile) {
      panel.style.removeProperty('top');
      panel.style.removeProperty('left');
      panel.style.removeProperty('max-height');
      return;
    }
    const visual = window.visualViewport;
    const top = (visual?.offsetTop || 0)+8;
    const bottom = (visual?.offsetTop || 0)+(visual?.height || window.innerHeight)-8;
    panel.style.maxHeight = `${bottom-top}px`;
    const height = panel.offsetHeight;
    panel.style.top = `${Math.max(top,Math.min(bottom-height,bounds.top-height-5 >= top ? bounds.top-height-5 : bounds.bottom+5))}px`;
    panel.style.left = `${Math.max(8,Math.min(window.innerWidth-panel.offsetWidth-8,bounds.right-panel.offsetWidth))}px`;
  }, [open,mobile]);
  useEffect(() => {
    if (!open) return;
    host.current?.querySelector<HTMLButtonElement>('[role=menuitem]')?.focus({preventScroll:true});
    const close = (event:Event) => { if (!(event.target instanceof Node) || !host.current?.contains(event.target)) setOpen(false); };
    const closeOnResize = () => setOpen(false);
    document.addEventListener('pointerdown',close);
    document.addEventListener('scroll',close,true);
    window.addEventListener('resize',closeOnResize);
    window.visualViewport?.addEventListener('resize',closeOnResize);
    return () => {
      document.removeEventListener('pointerdown',close);
      document.removeEventListener('scroll',close,true);
      window.removeEventListener('resize',closeOnResize);
      window.visualViewport?.removeEventListener('resize',closeOnResize);
    };
  }, [open]);
  return <div className="chat-message-actions">
    {!message.deleted_at && canWrite && <button onClick={onReply}>Reply</button>}
    <div className="chat-more" ref={host} onBlur={event => { if (!event.currentTarget.contains(event.relatedTarget)) setOpen(false); }}
      onKeyDown={event => {
        if (event.key === 'Escape') { event.preventDefault(); setOpen(false); toggle.current?.focus(); }
        if (open && (event.key === 'ArrowDown' || event.key === 'ArrowUp' || event.key === 'Home' || event.key === 'End')) {
          event.preventDefault();
          const items = [...(host.current?.querySelectorAll<HTMLButtonElement>('[role=menuitem]:not(:disabled)') || [])];
          const index = items.indexOf(document.activeElement as HTMLButtonElement);
          const next = event.key === 'Home' ? 0 : event.key === 'End' ? items.length-1 : (index+(event.key === 'ArrowDown' ? 1 : -1)+items.length)%items.length;
          items[next]?.focus();
        }
      }}>
      <button ref={toggle} className="chat-more-toggle" aria-label={`More actions for ${message.author_name}'s message`} aria-haspopup="menu" aria-expanded={open} onClick={() => setOpen(!open)}>•••</button>
      {open && <div ref={menu} className="chat-message-menu" role="menu" aria-label="Message actions" onClick={() => { setOpen(false); toggle.current?.focus(); }}>
        <button role="menuitem" onClick={onCopy}>Copy message link</button>
        {!message.deleted_at && canWrite && <>
          <button role="menuitem" onClick={onLink}>Connect to task / session</button>
          <button role="menuitem" disabled={busy} onClick={onAgent}>Send context to new session</button>
          {canEdit && <><button role="menuitem" onClick={onEdit}>Edit message</button><button role="menuitem" className="danger" onClick={onDelete}>Delete message</button></>}
        </>}
        {mobile && <button role="menuitem">Close message actions</button>}
      </div>}
    </div>
  </div>;
}

/** Starts an Agent Chat session on a chosen bot, optionally carrying a chat message as context. */
function NewSessionDialog({message,error,busy,close,start}:{message?:ChatMessage;error:string;busy:boolean;close:()=>void;start:(botId:string)=>void}) {
  const [bot,setBot]=useState('');
  return <div className="modal-backdrop"><section className="modal" role="dialog" aria-modal="true" aria-label="Start an Agent Chat session">
    <h2>New Agent Chat session</h2>
    <p className="muted">{message?`The session opens with ${message.author_name}'s message as a draft. Nothing is sent until you start a turn.`:'Sessions belong to a bot and are shared with the whole team.'}</p>
    <ErrorNotice message={error}/>
    <form onSubmit={e=>{e.preventDefault();start(bot);}}><BotSelect value={bot} onChange={setBot}/><button className="primary" disabled={busy||!bot}>Start session</button></form>
    <button onClick={close}>Cancel</button>
  </section></div>;
}
function MessageLinks({message,close}:{message:ChatMessage;close:()=>void}) {
  const {command}=useWorkspace();const navigate=useMountedNavigate();
  const boards=useResource(`${API}/boards?limit=100`,boardsSchema,undefined,undefined,'boards');
  const [board,setBoard]=useState('');const [bot,setBot]=useState('');const [session,setSession]=useState('');
  const sessions=useResource(bot?`${API}/bots/${bot}/sessions?limit=100`:null,sessionsSchema,undefined,undefined,'id');
  const [createdTask,setCreatedTask]=useState<{id:string;boardId:string}>();
  const [title,setTitle]=useState(message.body.slice(0,100));const action=useAction();const contextCommand=useRef(uuid());
  return <div className="modal-backdrop"><section className="modal" role="dialog" aria-modal="true" aria-label="Message task links">
    <h2>Connect this conversation</h2>
    <ErrorNotice message={action.error||boards.error||sessions.error}/><Loading loading={boards.loading||sessions.loading}/>
    <form onSubmit={e=>{e.preventDefault();void action.run(async()=>{
      const target=await api(`${API}/boards/${encodeURIComponent(board)}`,'GET',undefined,undefined,boardSnapshot);
      const result=await command('note.create',target.board.id,{title,body:message.body});
      if(!result.note)throw new Error('Server did not return the created task');
      await command('link.create',target.board.id,{note_id:result.note.id,chat_message_id:message.id});
      setCreatedTask({id:result.note.id,boardId:target.board.id});
    });}}>
      <label>Task title<input value={title} onChange={e=>setTitle(e.target.value)} required/></label>
      <label>Board<select value={board} onChange={e=>setBoard(e.target.value)} required>
        <option value="">Select board</option>{boards.data?.boards.map(item=><option value={item.id} key={item.id}>{item.name}</option>)}
      </select></label>
      {!boards.loading&&!boards.data?.boards.length&&<p className="muted">Create a board in Tasks before creating a task from this message.</p>}
      {boards.hasMore&&<button type="button" onClick={()=>void action.run(boards.loadMore)}>Load more boards</button>}
      <button disabled={action.busy||!board}>Create task from message</button>
    </form>
    {createdTask&&<Link to={`/tasks/${createdTask.boardId}?note=${createdTask.id}`}>Open created task</Link>}
    <form onSubmit={e=>{e.preventDefault();void action.run(async()=>{
      const target=await api(`${API}/bots/${bot}/sessions/${encodeURIComponent(session)}`,'GET',undefined,undefined,sessionSchema);
      await api(`${API}/bots/${target.bot_id}/sessions/${target.id}/messages`,'POST',{message:`Selected chat context (${message.id}):\n${message.body}`,command_id:contextCommand.current});
      close();navigate(`/bots/${target.bot_id}/agent/${target.id}`);
    });}}>
      <BotSelect value={bot} onChange={value=>{setBot(value);setSession('');contextCommand.current=uuid();}} label="Agent's bot"/>
      <label>Send selected context to existing agent<select required value={session} onChange={e=>{setSession(e.target.value);contextCommand.current=uuid();}}>
        <option value="">Select idle session</option>{sessions.data?.map(item=><option value={item.id} key={item.id}>{item.title||'Untitled session'}</option>)}
      </select></label>
      <p className="muted">This explicitly starts a turn and may incur model costs. Busy sessions reject direct turns; queue from Agent instead.</p>
      <button disabled={action.busy||!session}>Send context and start turn</button>
    </form>
    {sessions.hasMore&&<button onClick={()=>void action.run(sessions.loadMore)}>Load more sessions</button>}
    <AttachMessageTask message={message}/><button onClick={close}>Close</button>
  </section></div>;
}
function AttachMessageTask({message}:{message:ChatMessage}) {
  const {command}=useWorkspace();const [id,setId]=useState('');
  const [linked,setLinked]=useState<{id:string;board:string}>();const action=useAction();
  return <section><h3>Attach to an existing task</h3><ErrorNotice message={action.error}/><form onSubmit={e=>{e.preventDefault();void action.run(async()=>{
    const detail=await api(`${API}/notes/${encodeURIComponent(id)}`,'GET',undefined,undefined,z.object({note:z.object({id:z.string().uuid(),board_id:z.string().uuid()})}));
    const target=await api(`${API}/boards/${detail.note.board_id}`,'GET',undefined,undefined,boardSnapshot);
    await command('link.create',target.board.id,{note_id:detail.note.id,chat_message_id:message.id});
    setLinked({id:detail.note.id,board:target.board.id});
  });}}><label>Task ID<input required value={id} onChange={e=>setId(e.target.value)}/></label><button disabled={action.busy}>Link message to task</button></form>{linked&&<Link to={`/tasks/${linked.board}?note=${linked.id}`}>Open linked task</Link>}</section>;
}
