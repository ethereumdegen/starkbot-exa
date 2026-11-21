import { useEffect, useRef, useState } from 'react';
import { Link, Navigate, useLocation, useParams } from 'react-router-dom';
import { z } from 'zod';
import { ApiError, api, native, position, serverOrigin, uuid } from './transport';
import { approvalSchema, boardSchema, date, memberSchema, modelCatalogSchema, pendingSchema, pretty, runSchema, sessionReadSchema, sessionSchema, transcriptSchema, type ModelCatalog, type Session } from './models';
import { ErrorNotice, Loading, SecondarySidebar, useAction, useProjectNavigate, useProjectScope, useResource } from './state';
import { useProject } from './Projects';
const sessionsSchema=z.array(sessionSchema),runsSchema=z.array(runSchema),inputsSchema=z.array(pendingSchema),approvalsSchema=z.array(approvalSchema),membersSchema=z.array(memberSchema),readSchema=z.array(sessionReadSchema);
const traceSchema=z.array(z.object({id:z.number().or(z.string()),kind:z.string(),data:z.unknown(),created_at:z.string()}));
const contextSchema=z.object({context:z.string().optional(),chatMessage:z.string().optional()});
const taskBoardSchema=z.object({note:z.object({board_id:z.string()})}),linkedBoardSchema=z.object({board:boardSchema});
export function AgentPage(){
 const {base,projectId,canWrite}=useProjectScope();const project=useProject();const {sessionId}=useParams();const navigate=useProjectNavigate();const location=useLocation();const context=contextSchema.safeParse(location.state);
 const root=`/projects/${project.id}/agent`;
 const sessions=useResource(`${base}/sessions?limit=100`,sessionsSchema,'project',projectId,'id');
 const reads=useResource(`${base}/sessions/read-state?limit=100`,readSchema,'project',projectId,'read-state');
 const session=useResource(sessionId?`${base}/sessions/${sessionId}`:null,sessionSchema,'session',sessionId);
 const valid=session.data?.id === sessionId && session.data?.project_id === project.id;
 const resourceId=valid?sessionId:undefined;
 const runs=useResource(resourceId?`${base}/sessions/${resourceId}/runs?limit=100`:null,runsSchema,'session',resourceId,'id');
 const transcript=useResource(resourceId?`${base}/sessions/${resourceId}/messages?tail=true&limit=100`:null,transcriptSchema,'session',resourceId,'tail');
 const inputs=useResource(resourceId?`${base}/sessions/${resourceId}/inputs`:null,inputsSchema,'session',resourceId);
 const members=useResource(`${base}/members`,membersSchema);
 const catalog=useResource(`${base}/models`,modelCatalogSchema);
 const [provider,setProvider]=useState(''),[model,setModel]=useState('');
 const [serverLocked,setServerLocked]=useState(false);
 useEffect(()=>setServerLocked(false),[sessionId]);
 useEffect(()=>{setProvider(session.data?.provider||catalog.data?.default_provider||'');setModel(session.data?.model||catalog.data?.default_model||'');},[session.data?.id,session.data?.provider,session.data?.model,catalog.data?.default_provider,catalog.data?.default_model]);
 const [search,setSearch]=useState(''),[task,setTask]=useState(''),[archived,setArchived]=useState(false),[message,setMessage]=useState(''),[mode,setMode]=useState('turn'),[evidence,setEvidence]=useState(false),[selectedRun,setSelectedRun]=useState(''),[diff,setDiff]=useState<unknown>();const action=useAction();const inputId=useRef(uuid());
 const latest=runs.data?.slice().sort((a,b)=>a.created_at.localeCompare(b.created_at)).at(-1);const active=latest&&['queued','running','awaiting_input'].includes(latest.status)?latest:undefined;const runId=selectedRun||latest?.id;
 const approvals=useResource(resourceId&&runId?`${base}/runs/${runId}/approvals?limit=100`:null,approvalsSchema,'session',resourceId,'id');const trace=useResource(evidence&&resourceId&&runId?`${base}/runs/${runId}/trace?limit=100`:null,traceSchema,'session',resourceId,'id');
 const refresh=async()=>{await Promise.all([session.refresh(),sessions.refresh(),runs.refresh(),transcript.refresh(),inputs.refresh(),approvals.refresh()]);};
 useEffect(()=>{setMessage(context.success?context.data.context||'':'');setSelectedRun('');setDiff(undefined);setEvidence(false);inputId.current=uuid();},[sessionId,project.id]);
 useEffect(()=>{setMode(active?'queue':'turn');},[active?.id]);
 useEffect(()=>{if(!active)return;const timer=window.setInterval(()=>void Promise.all([runs.refresh(),transcript.refresh(),approvals.refresh(),inputs.refresh()]).catch(()=>{}),4000);return()=>clearInterval(timer);},[active?.id]);
 useEffect(()=>{if(!resourceId)return;let live=true;const mark=async()=>{if(document.visibilityState!=='visible')return;const read=await api(`${base}/sessions/${resourceId}/read`,'GET',undefined,undefined,sessionReadSchema);await transcript.refresh();if(live){await api(`${base}/sessions/${resourceId}/read`,'POST',{position:read.head});await reads.refresh();}};void mark().catch(()=>{});const timer=window.setInterval(()=>void mark().catch(()=>{}),3000);return()=>{live=false;clearInterval(timer);};},[resourceId,base]);
 const create=()=>void action.run(async()=>{const created=await api(`${base}/sessions`,'POST',{},undefined,sessionSchema);navigate(`${root}/${created.id}`,{state:context.success?context.data:null});await sessions.refresh();});
 const modelLocked=serverLocked||!!session.data?.run_status||!!runs.data?.length||!!transcript.data?.length;
 const modelChecking=runs.loading||transcript.loading||!!runs.error||!!transcript.error;
 useEffect(()=>{if(modelLocked){setProvider(session.data?.provider||'');setModel(session.data?.model||'');}},[modelLocked,session.data?.provider,session.data?.model]);
 const modelReady=!!provider&&!!model;
 const selectedProvider=catalog.data?.providers.find(item=>item.id===provider);
 const modelChanged=provider!==session.data?.provider||model!==session.data?.model;
 const saveModel=async()=>{
  if(!modelReady)throw new Error('Wait for the project model choices to load.');
  try{await api(`${base}/sessions/${sessionId}`,'PATCH',{provider,model});}
  catch(reason){if(reason instanceof ApiError&&reason.status===409)setServerLocked(true);throw reason;}
 };
 if (session.data && session.data.id === sessionId && session.data.project_id && session.data.project_id !== project.id) return <Navigate replace to={{pathname:`/projects/${session.data.project_id}/agent/${sessionId}`,search:location.search,hash:location.hash}}/>;
 return <main className="workspace split">
  <SecondarySidebar label="Agent sessions">
   <div className="section-title"><h2>Agent sessions</h2>{canWrite&&<button disabled={action.busy} onClick={create}>New</button>}</div>
   <label>Search titles<input value={search} onChange={e=>setSearch(e.target.value)}/></label>
   <label>Task ID<input value={task} onChange={e=>setTask(e.target.value)}/></label>
   <label className="check"><input type="checkbox" checked={archived} onChange={e=>setArchived(e.target.checked)}/>Include archived</label>
   <ErrorNotice message={sessions.error||reads.error}/>
   {sessions.data?.filter(item=>item.project_id===project.id&&(archived||!item.archived)&&item.title.toLowerCase().includes(search.toLowerCase())&&(!task||item.task_id?.includes(task))).map(item=><Link className={`resource-link ${item.id===sessionId?'selected':''}`} key={item.id} to={`${root}/${item.id}`}><strong>{item.title||'Untitled session'}</strong><small>{item.provider||catalog.data?.default_provider||'Saved draft'} · {date(item.updated_at||item.created_at)}<br/>By {members.data?.find(member=>member.user_id===item.user_id)?.display_name||item.user_id||'Teammate'}</small><span className="badge">{position(reads.data?.find(read=>read.session_id===item.id)?.unread||'0')>0n?'Unread updates':item.run_status||'No runs'}</span></Link>)}
   {sessions.hasMore&&<button onClick={()=>void action.run(async()=>{await Promise.all([sessions.loadMore(),reads.loadMore()]);})}>Load more sessions</button>}
  </SecondarySidebar>
  <section className="main-panel"><ErrorNotice message={action.error||session.error||runs.error||transcript.error}/><Loading loading={!!sessionId&&session.loading}/>
   {valid&&session.data?<>
    <header className="page-header"><div><h1>{session.data.title||'New session'}</h1><p>{session.data.provider&&session.data.model?`${session.data.provider} / ${session.data.model}`:provider&&model?`${provider} / ${model} (default, not yet saved)`:'Loading model selection…'}</p><p className="muted">{session.data.repo||'Empty project'} · Workspace: {session.data.workspace_id||'Not provisioned'}</p>{session.data.task_id&&<TaskLink taskId={session.data.task_id}/>}</div>
     {canWrite&&<div className="inline-actions"><button onClick={()=>{const title=prompt('Session title',session.data?.title);if(title)void action.run(async()=>{await api(`${base}/sessions/${sessionId}`,'PATCH',{title});await refresh();});}}>Rename</button><button onClick={()=>void action.run(async()=>{await api(`${base}/sessions/${sessionId}`,'PATCH',{archived:!session.data?.archived});await refresh();})}>{session.data.archived?'Reopen':'Archive'}</button><button onClick={()=>{if(confirm('Release the workspace binding? This does not stop or delete the remote machine.'))void action.run(async()=>{await api(`${base}/sessions/${sessionId}/release-workspace`,'POST',{});await refresh();});}}>Release workspace</button></div>}
    </header>
    <ModelSelection session={session.data} catalog={catalog.data} loading={catalog.loading} error={catalog.error} retry={()=>void action.run(catalog.refresh)} provider={provider} model={model} locked={modelLocked} checking={modelChecking} busy={action.busy} changed={modelChanged} changeProvider={value=>{setProvider(value);setModel(catalog.data&&value===catalog.data.default_provider?catalog.data.default_model:catalog.data?.providers.find(item=>item.id===value)?.models[0]?.id||'');}} changeModel={setModel} save={()=>void action.run(async()=>{await saveModel();await refresh();})} create={create}/>
    <PermissionSettings key={`${session.data.id}:${JSON.stringify(session.data.policy)}`} session={session.data} saved={refresh}/>
    <div className="agent-transcript" role="log" aria-label="Shared agent transcript">
     {transcript.data?.map((entry,index)=><article className={`transcript-entry ${entry.role} ${entry.is_error?'failed':''}`} key={index}><header><strong>{entry.author_name||members.data?.find(member=>member.user_id===entry.user_id)?.display_name||entry.user_id||entry.role}</strong></header>{entry.text&&<pre className="prose">{entry.text}</pre>}{entry.tool_calls.map(tool=><details key={tool.id}><summary>Tool call · {tool.name}</summary><pre>{pretty(tool.arguments)}</pre></details>)}</article>)}
     {transcript.hasMore&&<button onClick={()=>void action.run(transcript.loadMore)}>Load earlier transcript</button>}<ErrorNotice message={latest?.error || undefined}/>
    </div>
    {latest&&<div className="run-status"><span className="badge">{latest.status}</span><span>{latest.usage.input_tokens} input / {latest.usage.output_tokens} output tokens</span>{canWrite&&<><button onClick={()=>void action.run(async()=>{await api(`${base}/runs/${latest.id}/reconcile`,'POST',{});await refresh();})}>Reconcile known remote jobs</button>{active&&<button onClick={()=>{if(confirm('Stop new agent work? Existing remote jobs may still run.'))void action.run(async()=>{await api(`${base}/runs/${active.id}/cancel`,'POST',{});await refresh();});}}>Cancel new work</button>}</>}</div>}
    {approvals.data?.map(approval=><section className="approval" key={approval.id}><h3>Exact-action approval · {approval.status}</h3><p>{approval.tool_call.name} · expires {date(approval.expires_at)}</p><pre>{pretty(approval.tool_call.arguments)}</pre>{approval.status==='pending'&&canWrite&&[true,false].map(approved=><button key={String(approved)} disabled={action.busy} onClick={()=>void action.run(async()=>{await api(`${base}/approvals/${approval.id}/resolve`,'POST',{approved});await refresh();})}>{approved?'Approve this exact action':'Deny'}</button>)}</section>)}
    {inputs.data?.map(input=><article className="queued-inputs" key={input.id}><p>{input.message}</p><small>{input.user_id} · {date(input.created_at)} · queued</small>{canWrite&&<button onClick={()=>void action.run(async()=>{await api(`${base}/sessions/${sessionId}/inputs/${input.id}`,'DELETE');await inputs.refresh();})}>Remove queued input</button>}</article>)}
    {canWrite&&<form className="composer" onSubmit={e=>{e.preventDefault();void action.run(async()=>{
     if(!modelReady)throw new Error('Wait for the project model choices to load.');
     if(mode==='turn'&&selectedProvider?.configured===false)throw new Error('Ask a project admin to connect this provider in the Admin dashboard before starting a turn.');
     if(modelChanged){if(modelLocked)throw new Error('The model is locked after a session starts. Create a new session to change it.');if(modelChecking)throw new Error('Wait while the session start state is checked.');await saveModel();}
     const path=mode==='queue'?`sessions/${sessionId}/inputs`:mode==='steer'?`runs/${active?.id}/steer`:`sessions/${sessionId}/messages`;
     await api(`${base}/${path}`,'POST',{message,command_id:inputId.current});setMessage('');inputId.current=uuid();await refresh();
    });}}>
     <label>Input mode<select value={mode} onChange={e=>setMode(e.target.value)}>{!active&&<option value="turn">Start a new turn</option>}<option value="queue">Queue for next turn</option>{active&&<option value="steer">Steer current run</option>}</select></label>
     <label>Agent input<textarea required maxLength={64000} value={message} onChange={e=>{setMessage(e.target.value);inputId.current=uuid();}}/></label>
     <p className="muted">Uses this project's provider credentials and may incur costs. Coding tools execute remotely only; Buildr credentials are needed when remote coding starts. Adding compute applies to a new turn, not an existing run.</p>
     {!modelLocked&&modelChanged&&<p className="muted">Your selected provider and model will be saved when you send, or choose Save model above.</p>}
     <button className="primary" disabled={action.busy||!modelReady||(modelChanged&&modelChecking)||(mode==='turn'&&selectedProvider?.configured===false)}>{mode==='steer'?'Submit steering':mode==='queue'?'Queue input':'Start turn'}</button>
    </form>}
    <button aria-expanded={evidence} onClick={()=>setEvidence(!evidence)}>Evidence</button>
    {evidence&&<section className="evidence"><h2>Remote evidence</h2><label>Run<select value={runId||''} onChange={e=>setSelectedRun(e.target.value)}>{runs.data?.map(run=><option key={run.id} value={run.id}>{date(run.created_at)} · {run.status}</option>)}</select></label><button onClick={()=>void action.run(async()=>setDiff(await api(`${base}/sessions/${sessionId}/diff`)))}>Fetch current diff</button>{diff!==undefined&&<pre>{pretty(diff)}</pre>}{latest?.remote_job!==undefined&&<pre>{pretty(latest.remote_job)}</pre>}<ErrorNotice message={trace.error}/>{trace.data?.map(event=><details key={event.id}><summary>{event.kind} · {date(event.created_at)}</summary><pre>{pretty(event.data)}</pre></details>)}{trace.hasMore&&<button onClick={()=>void action.run(trace.loadMore)}>Load more evidence</button>}{runs.hasMore&&<button onClick={()=>void action.run(runs.loadMore)}>Load more runs</button>}{approvals.hasMore&&<button onClick={()=>void action.run(approvals.loadMore)}>Load more approvals</button>}<p className="muted">Only verified remote results and exit statuses prove completion. Cancelling does not kill a remote process.</p></section>}
   </>:sessionId&&!session.loading&&!session.error?<ErrorNotice message="This session is unavailable in this project."/>:<div className="empty"><h1>Agent sessions</h1><p>Choose a session or click New. New sessions are saved immediately with this project's default provider and model; no provider key or compute setup is needed to create one.</p></div>}
  </section>
 </main>;
}
function ModelSelection({session,catalog,loading,error,retry,provider,model,locked,checking,busy,changed,changeProvider,changeModel,save,create}:{session:Session;catalog?:ModelCatalog;loading:boolean;error:string;retry:()=>void;provider:string;model:string;locked:boolean;checking:boolean;busy:boolean;changed:boolean;changeProvider:(value:string)=>void;changeModel:(value:string)=>void;save:()=>void;create:()=>void}) {
 const {projectId,canWrite,admin}=useProjectScope();const selected=catalog?.providers.find(item=>item.id===provider);
 return <section className="model-selection" aria-labelledby="model-selection-heading">
  <h2 id="model-selection-heading">Session model</h2>
  {loading&&<p role="status" className="muted">Loading provider and model choices…</p>}
  <ErrorNotice message={error}/>{error&&<button disabled={busy} onClick={retry}>Retry model choices</button>}
  <div className="form-row">
   <label>Provider<select value={provider} disabled={!canWrite||locked||checking||busy||!catalog} onChange={e=>changeProvider(e.target.value)}>{!provider&&<option value="">Loading providers…</option>}{provider&&!catalog?.providers.some(item=>item.id===provider)&&<option value={provider}>{provider} (current)</option>}{catalog?.providers.map(item=><option key={item.id} value={item.id}>{item.name}</option>)}</select></label>
   <label>Model<select value={model} disabled={!canWrite||locked||checking||busy||!catalog} onChange={e=>changeModel(e.target.value)}>{!model&&<option value="">Loading models…</option>}{model&&!selected?.models.some(item=>item.id===model)&&<option value={model}>{model}{session.model===model?' (current)':''}</option>}{selected?.models.map(item=><option key={item.id} value={item.id}>{item.name}</option>)}</select></label>
  </div>
  {locked?<p className="muted">Model locked: this session has started. Create a new session to choose another provider or model. {canWrite&&<button disabled={busy} onClick={create}>Create new session</button>}</p>:<><p className="muted">You can change this selection until the first run or consumed provider context. Model availability depends on your provider account.</p>{checking&&<p role="status" className="muted">Checking whether this session has started…</p>}{canWrite&&<button disabled={busy||checking||!catalog||!provider||!model||!changed} onClick={save}>Save model</button>}</>}
  {selected&&<p role="status" className={selected.configured?'muted':'notice'}>{selected.configured?`${selected.name} connected. This does not guarantee access to every listed model.`:<>{selected.name} API key is not connected. {admin?native?<a href={`${serverOrigin()}/projects/${projectId}/admin`} target="_blank" rel="noreferrer">Open Admin dashboard in your browser</a>:<Link to={`/projects/${projectId}/admin`}>Connect it in Admin dashboard</Link>:<>Ask a project admin to connect it in the Admin dashboard.</>} You can save this session without a key; starting inference requires a connected provider.</>}</p>}
  <p className="muted">Conversational inference does not require Buildr. Remote coding tools require an active Buildr connection.</p>
 </section>;
}
const permissionFields=['allow_provision','allow_write','allow_shell','allow_publish','allow_public_preview'] satisfies (keyof Session['policy'])[];
function PermissionSettings({session,saved}:{session:Session;saved:()=>Promise<void>}){const {base,canWrite}=useProjectScope();const [policy,setPolicy]=useState(session.policy);const action=useAction();return <details><summary>Requested execution permissions</summary><ErrorNotice message={action.error}/><p className="muted">Requested permissions are not authorization. Project policy, membership, quotas, credential revocation and exact-action approvals still limit execution. Shell access permits arbitrary code and network access on the remote machine, never this host.</p>{permissionFields.map(field=><label className="check" key={field}><input type="checkbox" disabled={!canWrite} checked={policy[field]} onChange={e=>setPolicy(value=>({...value,[field]:e.target.checked}))}/>{field.replace('allow_','').replaceAll('_',' ')}</label>)}{canWrite&&<button disabled={action.busy} onClick={()=>void action.run(async()=>{await api(`${base}/sessions/${session.id}`,'PATCH',{policy});await saved();})}>Save requested permissions</button>}</details>;}
function TaskLink({taskId}:{taskId:string}){const {base,projectId}=useProjectScope();const note=useResource(`${base}/notes/${taskId}`,taskBoardSchema);const board=useResource(note.data?`${base}/boards/${note.data.note.board_id}`:null,linkedBoardSchema);return board.data?<Link to={`/projects/${board.data.board.project_id}/tasks/${board.data.board.id}?note=${taskId}`}>Open linked task</Link>:<span>Task {taskId}<ErrorNotice message={note.error||board.error}/></span>;}
