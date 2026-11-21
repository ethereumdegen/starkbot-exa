import { createContext, useCallback, useContext, useEffect, useRef, useState, type ReactNode } from 'react';
import { z } from 'zod';
import { api, ApiError, errorText, Realtime, uuid, type Stream, type Data } from './transport';
import { commandResult, type Me } from './models';
interface OrgState { orgId:string; me:Me; realtime:Realtime | null; status:string; base:string; canWrite:boolean; admin:boolean; command:(operation:string,resource_id:string,payload:Data,id?:string)=>Promise<z.infer<typeof commandResult>> }
const OrgContext = createContext<OrgState | null>(null);
export function OrganizationProvider({orgId,me,children}:{orgId:string;me:Me;children:ReactNode}) {
  const [status,setStatus] = useState('Connecting');
  const [realtime,setRealtime] = useState<Realtime|null>(null);
  const unresolved=useRef(new Map<string,string>());
  const base = `/api/v2/orgs/${orgId}`;
  useEffect(() => { const connection = new Realtime(orgId,setStatus); setRealtime(connection); return () => { connection.close(); }; },[orgId]);
  const role = me.organizations.find(org => org.id === orgId)?.role;
  const command = useCallback(async(operation:string,resource_id:string,payload:Data,id?:string)=>{
    const fingerprint=JSON.stringify([operation,resource_id,payload]);
    const existing=unresolved.current.get(fingerprint);
    if(!id&&!existing&&unresolved.current.size>=256)throw new Error('Too many commands have unknown outcomes. Reconnect and reconcile before sending more.');
    const commandId=id||existing||uuid();
    unresolved.current.set(fingerprint,commandId);
    try{const result=await api(`${base}/commands`,'POST',{id:commandId,operation,resource_id,payload},undefined,commandResult);unresolved.current.delete(fingerprint);return result;}
    catch(reason){if(reason instanceof ApiError&&reason.status>=400&&reason.status<500)unresolved.current.delete(fingerprint);throw reason;}
  },[base]);
  return <OrgContext.Provider value={{orgId,me,realtime,status,base,canWrite:role !== 'viewer',admin:role === 'admin' || role === 'owner',command}}>{children}</OrgContext.Provider>;
}
export function useOrg() { const org = useContext(OrgContext); if (!org) throw new Error('Organization context missing'); return org; }
export function useResource<T>(path:string|null,schema:z.ZodType<T,z.ZodTypeDef,unknown>,stream?:Stream,resourceId?:string,pagination?:'header'|'tail'|'id'|'read-state'|'channels'|'boards'|'notes'|'projects') {
  const {realtime} = useOrg();
  const [data,setData] = useState<T>(); const [error,setError] = useState(''); const [loading,setLoading] = useState(true);
  const [loadedPath,setLoadedPath] = useState<string|null>();
  const loader = useRef<()=>Promise<void>>(async()=>{});
  const pages = useRef(1); const [hasMore,setHasMore] = useState(false);
  useEffect(() => {
    let live = true; let chain = Promise.resolve(); const abort = new AbortController();
    setData(undefined); setError(''); setLoading(true);
    pages.current=1;
    const load = () => {
      chain = chain.catch(()=>{}).then(async()=> {
        if (!path || !live) return;
        try {
          let cursor:string|null=null; let value:T=await api(path,'GET',undefined,abort.signal,schema,next=>{cursor=next;});
          const collection=pagination==='channels'||pagination==='boards'||pagination==='notes'||pagination==='projects'?pagination:null;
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
          if (live) { setData(value); setLoadedPath(path); setError(''); if (stream && resourceId && typeof value === 'object' && value !== null && 'cursor' in value) realtime?.snapshot(stream,resourceId,value.cursor); }
        } catch (reason) { if (live && !abort.signal.aborted) { setError(errorText(reason)); throw reason; } }
        finally { if (live) setLoading(false); }
      });
      return chain;
    };
    loader.current = load;
    const unsubscribe = stream && resourceId ? realtime?.subscribe(stream,resourceId,load) : undefined;
    void load().catch(()=>{});
    return () => { live=false; abort.abort(); unsubscribe?.(); };
  },[path,schema,realtime,stream,resourceId,pagination]);
  const refresh = useCallback(()=>loader.current(),[]);
  const loadMore=useCallback(()=>{pages.current++;return loader.current();},[]);
  return {data:loadedPath===path?data:undefined,error,loading:loading||(loadedPath!==path&&!error&&!!path),refresh,setData,hasMore:loadedPath===path&&hasMore,loadMore};
}
export function useAction() { const [error,setError] = useState(''); const [busy,setBusy] = useState(false); const run = async <T,>(action:()=>Promise<T>):Promise<T|undefined> => {setError('');setBusy(true);try{return await action();}catch(reason){setError(errorText(reason));return undefined;}finally{setBusy(false);}}; return {error,setError,busy,run}; }
export function ErrorNotice({message}:{message?:string}) { return message ? <div className="notice error" role="alert">{message}</div> : null; }
export function Loading({loading}:{loading:boolean}) { return loading ? <p className="muted" role="status">Loading workspace…</p> : null; }
