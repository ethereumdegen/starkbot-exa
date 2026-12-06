import { createContext, useCallback, useContext, useEffect, useRef, useState, type ReactNode } from 'react';
import { useLocation, useNavigate, type NavigateOptions, type To } from 'react-router-dom';
import { z } from 'zod';
import { api, ApiError, errorText, Realtime, uuid, type Envelope, type Stream, type Data } from './transport';
import { commandResult, type Bot, type Me } from './models';
/** Every instance route lives under `/api/v3` (one instance = one team; no tenant segment). */
export const API = '/api/v3';
interface WorkspaceState { me:Me; realtime:Realtime | null; status:string; canWrite:boolean; admin:boolean; refreshAuthority:()=>Promise<void>; command:(operation:string,resource_id:string,payload:Data,id?:string)=>Promise<z.infer<typeof commandResult>> }
const WorkspaceContext = createContext<WorkspaceState | null>(null);
/** The signed-in instance: one realtime socket, the caller's role and the collaboration command channel. */
export function WorkspaceProvider({me,refreshAuthority,children}:{me:Me;refreshAuthority:()=>Promise<void>;children:ReactNode}) {
  const [status,setStatus] = useState('Connecting');
  const [realtime,setRealtime] = useState<Realtime|null>(null);
  const unresolved=useRef(new Map<string,string>());
  useEffect(() => { const connection = new Realtime(setStatus); setRealtime(connection); return () => { connection.close(); }; },[]);
  const command = useCallback(async(operation:string,resource_id:string,payload:Data,id?:string)=>{
    const fingerprint=JSON.stringify([operation,resource_id,payload]);
    const existing=unresolved.current.get(fingerprint);
    if(!id&&!existing&&unresolved.current.size>=256)throw new Error('Too many commands have unknown outcomes. Reconnect and reconcile before sending more.');
    const commandId=id||existing||uuid();
    unresolved.current.set(fingerprint,commandId);
    try{const result=await api(`${API}/commands`,'POST',{id:commandId,operation,resource_id,payload},undefined,commandResult);unresolved.current.delete(fingerprint);return result;}
    catch(reason){if(reason instanceof ApiError&&reason.status>=400&&reason.status<500)unresolved.current.delete(fingerprint);throw reason;}
  },[]);
  // Member and admin actions also need a control/admin credential (API keys carry a scope; browser sessions are admin-scoped).
  const canWrite=me.user.role!=='viewer'&&me.credential.scope!=='read';
  const admin=me.user.role==='admin'&&me.credential.scope==='admin';
  return <WorkspaceContext.Provider value={{me,realtime,status,canWrite,admin,refreshAuthority,command}}>{children}</WorkspaceContext.Provider>;
}
export function useWorkspace() { const workspace = useContext(WorkspaceContext); if (!workspace) throw new Error('Workspace context missing'); return workspace; }
interface BotScope { bot:Bot; base:string; root:string; manage:boolean }
const BotContext = createContext<BotScope | null>(null);
/** One bot's pages: `base` is its API root (`/api/v3/bots/{id}`), `root` its route; `manage` mirrors the server's bot-manager rule (an admin, or its creator with member authority). */
export function BotProvider({bot,children}:{bot:Bot;children:ReactNode}) {
  const {me,admin,canWrite}=useWorkspace();
  return <BotContext.Provider value={{bot,base:`${API}/bots/${bot.id}`,root:`/bots/${bot.id}`,manage:admin||(canWrite&&bot.created_by===me.user.id)}}>{children}</BotContext.Provider>;
}
export function useBotScope() { const scope = useContext(BotContext); if (!scope) throw new Error('Bot context missing'); return scope; }
export function WorkspaceConnection() {
  const {status,refreshAuthority}=useWorkspace();const refresh=useRef(refreshAuthority);refresh.current=refreshAuthority;
  useEffect(()=>{if(status.startsWith('Connected'))void refresh.current().catch(()=>{});},[status]);
  return <span className={`connection${status.startsWith('Connected')?' online':''}`} role="status" title={status} aria-label={status}><span className="primary-label">{status}</span></span>;
}
/** `navigate` that ignores calls after the page unmounted (an async action finishing late). */
export function useMountedNavigate() {
  const navigate=useNavigate();const active=useRef(true);
  useEffect(()=>{active.current=true;return()=>{active.current=false;};},[]);
  return useCallback((to:To,options?:NavigateOptions)=>{if(active.current)navigate(to,options);},[navigate]);
}
/** `instance` stream events that change each instance-wide list (`instance.activity` carries the collaboration command's `action`). */
const activity=(event:Envelope,pattern:RegExp)=>event.kind==='instance.activity'&&typeof event.data.action==='string'&&pattern.test(event.data.action);
export const instanceEvents={
  bots:(event:Envelope)=>event.kind.startsWith('bot.'),
  members:(event:Envelope)=>event.kind.startsWith('membership.'),
  integrations:(event:Envelope)=>event.kind.startsWith('integration.'),
  channels:(event:Envelope)=>event.kind==='instance.channel_created'||activity(event,/^(chat|channel)\./),
  boards:(event:Envelope)=>activity(event,/^board\.(create|update)$/),
};
/** A GET snapshot, reloaded on events of (`stream`, `resourceId`) for which `relevant` holds (default: every event). */
export function useResource<T>(path:string|null,schema:z.ZodType<T,z.ZodTypeDef,unknown>,stream?:Stream,resourceId?:string,pagination?:'header'|'tail'|'id'|'read-state'|'channels'|'boards'|'notes',relevant?:(event:Envelope)=>boolean) {
  const {realtime} = useContext(WorkspaceContext) || {realtime:null};
  const [data,setData] = useState<T>(); const [error,setError] = useState(''); const [loading,setLoading] = useState(true);
  const [loadedPath,setLoadedPath] = useState<string|null>();const [errorPath,setErrorPath]=useState<string|null>();
  const loader = useRef<()=>Promise<void>>(async()=>{});
  const pages = useRef(1); const [hasMore,setHasMore] = useState(false);
  const relevance = useRef(relevant); relevance.current = relevant;
  useEffect(() => {
    let live = true; let chain = Promise.resolve(); const abort = new AbortController();
    setData(undefined); setError(''); setLoading(!!path); setHasMore(false);
    pages.current=1;
    // The first snapshot's stream cursor is where the subscription starts.
    let first=true; let subscription:ReturnType<Realtime['subscribe']>|undefined;
    const load = () => {
      chain = chain.catch(()=>{}).then(async()=> {
        if (!path || !live) return;
        try {
          let cursor:string|null=null; let streamCursor:string|null=null;
          let value:T=await api(path,'GET',undefined,abort.signal,schema,next=>{cursor=next;},head=>{streamCursor=head;});
          if(streamCursor===null&&typeof value==='object'&&value!==null&&'cursor' in value&&typeof value.cursor==='string')streamCursor=value.cursor;
          const collection=pagination==='channels'||pagination==='boards'||pagination==='notes'?pagination:null;
          let metadata=collection?z.record(z.unknown()).parse(value):null;
          let more=collection?metadata?.has_more===true:Array.isArray(value)&&value.length>0&&(pagination==='header'?!!cursor:pagination==='tail'?!!cursor&&value.length>=100:value.length>=100);
          for(let page=1;pagination&&more&&page<pages.current;page++){
            const last=Array.isArray(value)?z.object({id:z.string().or(z.number()).optional(),session_id:z.string().optional()}).safeParse(value.at(-1)):null;
            const after=collection?(collection==='notes'?metadata?.next_before:metadata?.next_after):pagination==='header'||pagination==='tail'?cursor:last?.success?String(pagination==='read-state'?last.data.session_id:last.data.id):null;
            if(typeof after!=='string')break;
            const nextPage=await api(`${path}${path.includes('?')?'&':'?'}${collection==='notes'||pagination==='tail'?'before':'after'}=${encodeURIComponent(after)}`,'GET',undefined,abort.signal,schema,next=>{cursor=next;});
            if(collection){
              const next=z.record(z.unknown()).parse(nextPage);
              const previous=z.record(z.unknown()).parse(value);
              const items=z.array(z.unknown()).parse(previous[collection]);
              const additions=z.array(z.unknown()).parse(next[collection]);
              value=schema.parse({...previous,[collection]:[...items,...additions],has_more:next.has_more,next_after:next.next_after,next_before:next.next_before});
              metadata=next;more=next.has_more===true;
            }else{
              if(!Array.isArray(value)||!Array.isArray(nextPage))break;
              more=nextPage.length>0&&(pagination==='header'?!!cursor:pagination==='tail'?!!cursor&&nextPage.length>=100:nextPage.length>=100);
              value=schema.parse(pagination==='tail'?[...nextPage,...value]:[...value,...nextPage]);
            }
          }
          if(live)setHasMore(!!pagination&&more);
          if (live) { setData(value); setLoadedPath(path); setError(''); if(first){first=false;subscription?.ready(streamCursor);} }
        } catch (reason) { if (live && !abort.signal.aborted) {
          // A refused snapshot (4xx) won't heal by retrying: subscribe from 0. A server or network
          // failure stays "first" so the stream subscribes from the cursor of the next success.
          const refused=reason instanceof ApiError&&reason.status<500;
          if(first){if(refused){first=false;subscription?.ready(null);}else subscription?.ready(undefined);}
          setErrorPath(path); setError(errorText(reason)); if(reason instanceof ApiError&&[401,403,404].includes(reason.status))setData(undefined); throw reason; } }
        finally { if (live) setLoading(false); }
      });
      return chain;
    };
    loader.current = load;
    // A refused snapshot (4xx) already shows its error; only server or network failures count as a sync failure to retry.
    subscription = path && stream && resourceId ? realtime?.subscribe(stream,resourceId,()=>load().catch(reason=>{if(!(reason instanceof ApiError&&reason.status<500))throw reason;}),event=>relevance.current?.(event)??true) : undefined;
    void load().catch(()=>{});
    return () => { live=false; abort.abort(); subscription?.close(); };
  },[path,schema,realtime,stream,resourceId,pagination]);
  const refresh = useCallback(()=>loader.current(),[]);
  const loadMore=useCallback(()=>{pages.current++;return loader.current();},[]);
  return {data:loadedPath===path?data:undefined,error:errorPath===path?error:'',loading:!!path&&(loading||(loadedPath!==path&&!(errorPath===path&&error))),refresh,setData,hasMore:loadedPath===path&&hasMore,loadMore};
}
export function useAction() { const [error,setError] = useState(''); const [busy,setBusy] = useState(false); const run = async <T,>(action:()=>Promise<T>):Promise<T|undefined> => {setError('');setBusy(true);try{return await action();}catch(reason){setError(errorText(reason));return undefined;}finally{setBusy(false);}}; return {error,setError,busy,run}; }
export function ErrorNotice({message}:{message?:string}) { return message ? <div className="notice error" role="alert">{message}</div> : null; }
export function Loading({loading}:{loading:boolean}) { return loading ? <p className="muted" role="status">Loading workspace…</p> : null; }

const focusableSelector = 'a[href],button:not(:disabled),input:not(:disabled),textarea:not(:disabled),select:not(:disabled),[tabindex]:not([tabindex="-1"])';

export function useDialogFocus(active: boolean, onClose: () => void, returnId: string, initialId?: string) {
  const ref = useRef<HTMLElement>(null);
  const close = useRef(onClose);
  close.current = onClose;
  useEffect(() => {
    if (!active || !ref.current) return;
    const panel = ref.current;
    const previous = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const targets = () => Array.from(panel.querySelectorAll<HTMLElement>(focusableSelector)).filter(item => item.getClientRects().length > 0);
    const focusFirst = () => (targets()[0] || panel).focus({preventScroll:true});
    const initial = initialId ? document.getElementById(initialId) : panel.querySelector<HTMLElement>('[aria-current="page"]');
    if (initial && panel.contains(initial)) initial.focus({preventScroll:true});
    else focusFirst();
    const keydown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        close.current();
      } else if (event.key === 'Tab') {
        const items = targets();
        const first = items[0];
        const last = items.at(-1);
        if (!first) {
          event.preventDefault();
          panel.focus({preventScroll:true});
        } else if (event.shiftKey && (document.activeElement === first || document.activeElement === panel || !panel.contains(document.activeElement))) {
          event.preventDefault();
          last?.focus({preventScroll:true});
        } else if (!event.shiftKey && (document.activeElement === last || document.activeElement === panel || !panel.contains(document.activeElement))) {
          event.preventDefault();
          first.focus({preventScroll:true});
        }
      }
    };
    const focusin = (event: FocusEvent) => {
      if (event.target instanceof Node && !panel.contains(event.target)) focusFirst();
    };
    document.addEventListener('keydown', keydown, true);
    document.addEventListener('focusin', focusin);
    return () => {
      document.removeEventListener('keydown', keydown, true);
      document.removeEventListener('focusin', focusin);
      const target = document.getElementById(returnId);
      if (target?.getClientRects().length) target.focus({preventScroll:true});
      else if (previous?.isConnected && previous.getClientRects().length) previous.focus({preventScroll:true});
    };
  }, [active, returnId, initialId]);
  return ref;
}

export function useMobileNavigation() {
  const [mobile, setMobile] = useState(() => window.matchMedia('(max-width:700px), (max-width:1000px) and (pointer:coarse)').matches);
  useEffect(() => {
    const media = window.matchMedia('(max-width:700px), (max-width:1000px) and (pointer:coarse)');
    const update = () => setMobile(media.matches);
    update();
    media.addEventListener('change', update);
    return () => media.removeEventListener('change', update);
  }, []);
  return mobile;
}

export function SecondarySidebar({label,children}:{label:string;children:ReactNode}) {
  const mobile=useMobileNavigation();const [open,setOpen]=useState(false);const location=useLocation();
  const panel=useDialogFocus(mobile&&open,()=>setOpen(false),'secondary-toggle');
  useEffect(()=>{if(!mobile)setOpen(false);},[mobile]);
  useEffect(()=>{setOpen(false);},[location.pathname]);
  return <>
    <button id="secondary-toggle" className="secondary-toggle" aria-controls="secondary-sidebar" aria-expanded={open} onClick={()=>setOpen(value=>!value)}>{label}</button>
    {mobile&&open&&<div className="secondary-backdrop" aria-hidden="true" onClick={()=>setOpen(false)}/>}
    <aside id="secondary-sidebar" ref={panel} className={`sidebar secondary-sidebar${open?' secondary-open':''}`} aria-label={label} role={mobile&&open?'dialog':undefined} aria-modal={mobile&&open?true:undefined} tabIndex={-1} onClick={event=>{if(mobile&&event.target instanceof Element&&event.target.closest('a[href]'))setOpen(false);}}>
      <button className="secondary-close" aria-label={`Close ${label}`} onClick={()=>setOpen(false)}>Close</button>{children}
    </aside>
  </>;
}
