import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { Link, Navigate, useLocation, useParams } from 'react-router-dom';
import { z } from 'zod';
import { ApiError, api, native, position, serverOrigin, uuid } from './transport';
import { approvalSchema, boardSchema, date, memberSchema, modelCatalogSchema, pendingSchema, pretty, runSchema, sessionReadSchema, sessionSchema, transcriptSchema, type ModelCatalog, type Session } from './models';
import { ErrorNotice, Loading, SecondarySidebar, useAction, useDialogFocus, useMobileNavigation, useProjectNavigate, useProjectScope, useResource } from './state';
import { useProject } from './Projects';
import './Agent.css';
const sessionsSchema=z.array(sessionSchema),runsSchema=z.array(runSchema),inputsSchema=z.array(pendingSchema),approvalsSchema=z.array(approvalSchema),membersSchema=z.array(memberSchema),readSchema=z.array(sessionReadSchema);
const traceSchema=z.array(z.object({id:z.number().or(z.string()),kind:z.string(),data:z.unknown(),created_at:z.string()}));
const contextSchema=z.object({context:z.string().optional(),chatMessage:z.string().optional()});
const taskBoardSchema=z.object({note:z.object({board_id:z.string()})}),linkedBoardSchema=z.object({board:boardSchema});
export function AgentPage(){
 const {base,root,projectId,canWrite}=useProjectScope();const project=useProject();const {sessionId}=useParams();const navigate=useProjectNavigate();const location=useLocation();const context=contextSchema.safeParse(location.state);
 const mobile=useMobileNavigation();
 const rootPath=`${root}/agent`;const botMode=root.startsWith('/bots/');const settingsPage=location.pathname.endsWith('/settings');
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
 const [search,setSearch]=useState(''),[archived,setArchived]=useState(false),[message,setMessage]=useState(''),[mode,setMode]=useState('turn'),[evidence,setEvidence]=useState(false),[selectedRun,setSelectedRun]=useState(''),[diff,setDiff]=useState<unknown>();const action=useAction();const inputId=useRef(uuid());
 const [sending,setSending]=useState(false),[atBottom,setAtBottom]=useState(true);
 const [reviewingApprovals,setReviewingApprovals]=useState(false);
 const approvalRegion=useDialogFocus(mobile&&reviewingApprovals,()=>setReviewingApprovals(false),'agent-review-approvals');
 useEffect(()=>{setReviewingApprovals(false);},[sessionId,project.id,mobile]);
 const textarea=useRef<HTMLTextAreaElement>(null),conversation=useRef<HTMLDivElement>(null);
 const compositionActive=useRef(false),sendingInput=useRef(false),followConversation=useRef(true),historyScroll=useRef<{height:number;top:number}|null>(null);
 useEffect(()=>{followConversation.current=true;historyScroll.current=null;setAtBottom(true);compositionActive.current=false;},[sessionId,project.id]);
 useLayoutEffect(()=>{const field=textarea.current;if(field){field.style.height='auto';field.style.height=`${Math.min(field.scrollHeight+2,200)}px`;}},[message,valid,canWrite]);
 const latest=runs.data?.slice().sort((a,b)=>a.created_at.localeCompare(b.created_at)).at(-1);const active=latest&&['queued','running','awaiting_input'].includes(latest.status)?latest:undefined;const runId=selectedRun||latest?.id;
 const approvals=useResource(resourceId&&runId?`${base}/runs/${runId}/approvals?limit=100`:null,approvalsSchema,'session',resourceId,'id');const trace=useResource(evidence&&resourceId&&runId?`${base}/runs/${runId}/trace?limit=100`:null,traceSchema,'session',resourceId,'id');
 useLayoutEffect(()=>{
  const region=conversation.current;if(!region)return;
  if(historyScroll.current){region.scrollTop=historyScroll.current.top+region.scrollHeight-historyScroll.current.height;historyScroll.current=null;}
  else if(followConversation.current)region.scrollTop=region.scrollHeight;
 },[transcript.data,inputs.data,approvals.data,valid]);
 useEffect(()=>{
  const region=conversation.current,main=region?.closest<HTMLElement>('.agent-main'),bottom=main?.querySelector<HTMLElement>('.agent-bottom');
  if(!region||!main)return;
  const observer=new ResizeObserver(()=>{
   if(followConversation.current)region.scrollTop=region.scrollHeight;
   if(document.activeElement===textarea.current&&mobile)main.scrollTop=main.scrollHeight;
  });
  observer.observe(region);observer.observe(main);if(bottom)observer.observe(bottom);
  return()=>observer.disconnect();
 },[valid,mobile]);
 const refresh=async()=>{await Promise.all([session.refresh(),sessions.refresh(),runs.refresh(),transcript.refresh(),inputs.refresh(),approvals.refresh()]);};
 useEffect(()=>{setMessage(context.success?context.data.context||'':'');setSelectedRun('');setDiff(undefined);setEvidence(false);inputId.current=uuid();},[sessionId,project.id]);
 useEffect(()=>{setMode(active?'queue':'turn');},[active?.id]);
 useEffect(()=>{if(!active)return;const timer=window.setInterval(()=>void Promise.all([runs.refresh(),transcript.refresh(),approvals.refresh(),inputs.refresh()]).catch(()=>{}),4000);return()=>clearInterval(timer);},[active?.id]);
 useEffect(()=>{if(!resourceId)return;let live=true;const mark=async()=>{if(document.visibilityState!=='visible')return;const read=await api(`${base}/sessions/${resourceId}/read`,'GET',undefined,undefined,sessionReadSchema);await transcript.refresh();if(live){await api(`${base}/sessions/${resourceId}/read`,'POST',{position:read.head});await reads.refresh();}};void mark().catch(()=>{});const timer=window.setInterval(()=>void mark().catch(()=>{}),3000);return()=>{live=false;clearInterval(timer);};},[resourceId,base]);
 const create=()=>void action.run(async()=>{const created=await api(`${base}/sessions`,'POST',{},undefined,sessionSchema);navigate(`${rootPath}/${created.id}`,{state:context.success?context.data:null});await sessions.refresh();});
 useEffect(()=>{if(!botMode||sessionId||sessions.loading)return;const existing=sessions.data?.find(item=>!item.archived)||sessions.data?.[0];if(existing){navigate(`${rootPath}/${existing.id}`,{replace:true});}else if(canWrite&&!action.busy){void action.run(async()=>{const created=await api(`${base}/sessions`,'POST',{},undefined,sessionSchema);navigate(`${rootPath}/${created.id}`,{replace:true});await sessions.refresh();});}},[botMode,sessionId,sessions.loading,sessions.data?.length,canWrite,base,rootPath,navigate]);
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
 const pendingApprovals=approvals.data?.filter(approval=>approval.status==='pending')||[];
 const sendDisabled=action.busy||sending||!message.trim()||!modelReady||(modelChanged&&modelChecking)||(mode==='turn'&&selectedProvider?.configured===false);
 const submit=()=>{
  if(!canWrite||!valid||sendDisabled||sendingInput.current||compositionActive.current)return;
  sendingInput.current=true;setSending(true);
  void action.run(async()=>{
   if(!modelReady)throw new Error('Wait for the project model choices to load.');
   if(mode==='turn'&&selectedProvider?.configured===false)throw new Error('Ask a project admin to connect this provider in the Admin dashboard before starting a turn.');
   if(modelChanged){if(modelLocked)throw new Error('The model is locked after a session starts. Create a new session to change it.');if(modelChecking)throw new Error('Wait while the session start state is checked.');await saveModel();}
   const path=mode==='queue'?`sessions/${sessionId}/inputs`:mode==='steer'?`runs/${active?.id}/steer`:`sessions/${sessionId}/messages`;
   await api(`${base}/${path}`,'POST',{message,command_id:inputId.current});
   setMessage('');inputId.current=uuid();followConversation.current=true;setAtBottom(true);await refresh();
  }).finally(()=>{sendingInput.current=false;setSending(false);textarea.current?.focus({preventScroll:true});});
 };
 const searchTerm=search.trim().toLowerCase();
 if (session.data && session.data.id === sessionId && session.data.project_id && session.data.project_id !== project.id) return <Navigate replace to={{pathname:`/projects/${session.data.project_id}/agent/${sessionId}`,search:location.search,hash:location.hash}}/>;
 return <main className={`workspace split agent-workspace${settingsPage?' agent-settings-route':''}`}>
  <SecondarySidebar label="Agent sessions">
   <div className="section-title"><h2>{botMode?'Agent context':'Agent sessions'}</h2>{canWrite&&!botMode&&<button disabled={action.busy} onClick={create}>New session</button>}</div>
   <label>Search<input value={search} placeholder="Sessions or task IDs…" onChange={e=>setSearch(e.target.value)}/></label>
   <details className="agent-session-filters"><summary>Session filters</summary><label className="check"><input type="checkbox" checked={archived} onChange={e=>setArchived(e.target.checked)}/>Include archived</label></details>
   <ErrorNotice message={sessions.error||reads.error}/>
   {sessions.data?.filter(item=>item.project_id===project.id&&(archived||!item.archived)&&(!searchTerm||item.title.toLowerCase().includes(searchTerm)||item.task_id?.toLowerCase().includes(searchTerm))).map(item=><Link aria-current={item.id===sessionId?'page':undefined} className={`resource-link ${item.id===sessionId?'selected':''}`} key={item.id} to={`${rootPath}/${item.id}`}><strong>{item.title||'Untitled session'}</strong><small>{item.provider||catalog.data?.default_provider||'Saved draft'} · {date(item.updated_at||item.created_at)}<br/>By {members.data?.find(member=>member.user_id===item.user_id)?.display_name||item.user_id||'Teammate'}</small><span className="badge">{position(reads.data?.find(read=>read.session_id===item.id)?.unread||'0')>0n?'Unread updates':item.run_status||'No runs'}</span></Link>)}
   {sessions.hasMore&&<button disabled={action.busy} onClick={()=>void action.run(async()=>{await Promise.all([sessions.loadMore(),reads.loadMore()]);})}>Load more sessions</button>}
  </SecondarySidebar>
  <section className="main-panel agent-main">
   {valid&&session.data?<>
    <header className="agent-header">
     <div className="agent-heading"><h1>{session.data.title||'New session'}</h1><div className="agent-header-meta"><span>{session.data.archived?'Archived conversation':'Agent conversation'}</span>{session.data.task_id&&<TaskLink taskId={session.data.task_id}/>}</div></div>
     <Link className="agent-settings-trigger" aria-label="Session settings" to={`${rootPath}/${sessionId}/settings`}><span className="agent-model-summary">{model||'Loading model…'}</span><span>Settings</span></Link>
    </header>
    {settingsPage&&valid&&session.data&&<SessionSettings base={base} session={session.data} catalog={catalog.data} loading={catalog.loading} error={catalog.error} retry={()=>void action.run(catalog.refresh)} provider={provider} model={model} locked={modelLocked} checking={modelChecking} busy={action.busy} changed={modelChanged} changeProvider={value=>{setProvider(value);setModel(catalog.data&&value===catalog.data.default_provider?catalog.data.default_model:catalog.data?.providers.find(item=>item.id===value)?.models[0]?.id||'');}} changeModel={setModel} saveModel={saveModel} refresh={refresh}/>}
    <div className="agent-conversation-region">
     <div className="agent-conversation" ref={conversation} tabIndex={0} aria-label="Agent conversation" onScroll={e=>{const region=e.currentTarget;const nearBottom=region.scrollHeight-region.scrollTop-region.clientHeight<80;followConversation.current=nearBottom;setAtBottom(nearBottom);}}>
      <div className="agent-conversation-column">
       <ErrorNotice message={session.error||runs.error||transcript.error||inputs.error||approvals.error}/>
       <Loading loading={transcript.loading}/>
       {transcript.hasMore&&<button className="agent-history-button" disabled={action.busy} onClick={()=>void action.run(async()=>{const region=conversation.current;if(region){historyScroll.current={height:region.scrollHeight,top:region.scrollTop};followConversation.current=false;}try{await transcript.loadMore();}catch(reason){historyScroll.current=null;throw reason;}})}>Load earlier transcript</button>}
       {!transcript.loading&&!transcript.error&&!transcript.data?.length&&<div className="agent-welcome"><div className="agent-welcome-mark" aria-hidden="true">✦</div><h2>What would you like to work on?</h2><p>Ask a question, plan a change, or give your agent a task. This conversation is shared with your project.</p><span>{modelLocked?'Continue with this session’s saved model.':'Choose your model and permissions in Settings, or just start a conversation.'}</span></div>}
       <div className="agent-messages" role="log" aria-label="Shared agent transcript" aria-relevant="additions text">
        {transcript.data?.map((entry,index)=><article className={`agent-message agent-message-${entry.role==='user'?'user':entry.role==='tool'?'tool':'assistant'}${entry.is_error?' agent-message-failed':''}`} key={index}><header><strong>{entry.role==='assistant'?'Agent':entry.author_name||members.data?.find(member=>member.user_id===entry.user_id)?.display_name||entry.user_id||entry.role}</strong>{entry.is_error&&<span>Failed</span>}</header>{entry.text&&<div className="agent-message-text">{entry.text}</div>}{entry.tool_calls.map(tool=><details className="agent-tool-call" key={tool.id}><summary>Tool call · {tool.name}</summary><pre>{pretty(tool.arguments)}</pre></details>)}</article>)}
       </div>
       <ErrorNotice message={latest?.error||undefined}/>
       {!!approvals.data?.length&&<section className={`agent-approvals${mobile&&reviewingApprovals?' agent-approvals-mobile':''}`} ref={approvalRegion} tabIndex={-1} aria-label="Action approvals" role={mobile&&reviewingApprovals?'dialog':undefined} aria-modal={mobile&&reviewingApprovals?true:undefined}>
        {mobile&&reviewingApprovals&&<header className="agent-approval-header"><h2>Action approvals</h2><button onClick={()=>setReviewingApprovals(false)}>Close approvals</button></header>}
        {mobile&&reviewingApprovals&&<ErrorNotice message={action.error}/>}
        {approvals.data.map(approval=><section className={`approval agent-approval ${approval.status==='pending'?'agent-approval-pending':''}`} key={approval.id}><h3>{approval.status==='pending'?'Approval needed':`Action approval · ${approval.status}`}</h3><p><strong>{approval.tool_call.name}</strong> · expires {date(approval.expires_at)}</p>{approval.tool_call.name==='publish_repository'&&<p>Approves Git initialization, staging and commit, plus creation of a new GitHub repository and push of the exact source snapshot below. Private unless visibility explicitly says public; public makes this source visible to everyone. Provisioning consent does not approve publication.</p>}<details open={approval.status==='pending'}><summary>Exact action details</summary><pre>{pretty(approval.tool_call.arguments)}</pre>{approval.tool_call.name==='publish_repository'&&<><p>Bound source, workspace and owned publication branch</p><pre>{pretty(approval.binding)}</pre></>}</details>{approval.status==='pending'&&canWrite&&<div className="inline-actions">{[true,false].map(approved=><button className={approved?'primary':''} key={String(approved)} disabled={action.busy} onClick={()=>void action.run(async()=>{await api(`${base}/approvals/${approval.id}/resolve`,'POST',{approved});await refresh();})}>{approved?'Approve this exact action':'Deny'}</button>)}</div>}{approval.status==='pending'&&!canWrite&&<p className="muted">A project member with write access must resolve this approval.</p>}</section>)}</section>}
       {!!inputs.data?.length&&<section className="agent-queued" aria-label="Queued inputs"><h2>Queued for the next turn</h2>{inputs.data.map(input=><article key={input.id}><p>{input.message}</p><div><small>{members.data?.find(member=>member.user_id===input.user_id)?.display_name||input.user_id} · {date(input.created_at)}</small>{canWrite&&<button disabled={action.busy} onClick={()=>void action.run(async()=>{await api(`${base}/sessions/${sessionId}/inputs/${input.id}`,'DELETE');await inputs.refresh();})}>Remove queued input</button>}</div></article>)}</section>}
       <div className="agent-evidence-toggle"><button aria-expanded={evidence} aria-controls="agent-evidence" onClick={()=>setEvidence(!evidence)}>{evidence?'Hide remote evidence':'Remote evidence & run history'}</button></div>
       {evidence&&<section id="agent-evidence" className="evidence agent-evidence"><h2>Remote evidence</h2><label>Run<select value={runId||''} onChange={e=>setSelectedRun(e.target.value)}>{runs.data?.map(run=><option key={run.id} value={run.id}>{date(run.created_at)} · {run.status}</option>)}</select></label><button disabled={action.busy} onClick={()=>void action.run(async()=>setDiff(await api(`${base}/sessions/${sessionId}/diff`)))}>Fetch current diff</button>{diff!==undefined&&<pre>{pretty(diff)}</pre>}{latest?.remote_job!==undefined&&<pre>{pretty(latest.remote_job)}</pre>}<ErrorNotice message={trace.error}/>{trace.data?.map(event=><details key={event.id}><summary>{event.kind} · {date(event.created_at)}</summary><pre>{pretty(event.data)}</pre></details>)}{trace.hasMore&&<button disabled={action.busy} onClick={()=>void action.run(trace.loadMore)}>Load more evidence</button>}{runs.hasMore&&<button disabled={action.busy} onClick={()=>void action.run(runs.loadMore)}>Load more runs</button>}{approvals.hasMore&&<button disabled={action.busy} onClick={()=>void action.run(approvals.loadMore)}>Load more approvals</button>}<p className="muted">Only verified remote results and exit statuses prove completion. Cancelling does not kill a remote process.</p></section>}
      </div>
     </div>
     {!atBottom&&<button className="agent-jump-latest" onClick={()=>{const region=conversation.current;if(region)region.scrollTop=region.scrollHeight;followConversation.current=true;setAtBottom(true);}}>Jump to latest</button>}
    </div>
    <div className="agent-bottom">
     {latest&&<div className="agent-run-status"><span className={`agent-status-dot${active?' agent-status-active':''}`} aria-hidden="true"/><span role="status">{latest.status.replaceAll('_',' ')}</span><span className="agent-token-usage">{latest.usage.input_tokens.toLocaleString()} in / {latest.usage.output_tokens.toLocaleString()} out</span>{canWrite&&<details className="agent-run-actions"><summary>Run actions</summary><div><button className="agent-run-actions-close" type="button" onClick={event=>{const details=event.currentTarget.closest('details');if(details){details.open=false;details.querySelector('summary')?.focus({preventScroll:true});}}}>Close run actions</button><button disabled={action.busy} onClick={()=>void action.run(async()=>{await api(`${base}/runs/${latest.id}/reconcile`,'POST',{});await refresh();})}>Reconcile known remote jobs</button>{active&&<button disabled={action.busy} onClick={()=>{if(confirm('Stop new agent work? Existing remote jobs may still run.'))void action.run(async()=>{await api(`${base}/runs/${active.id}/cancel`,'POST',{});await refresh();});}}>Cancel new work</button>}</div></details>}</div>}
     {!!pendingApprovals.length&&<div className="agent-approval-alert" role="status"><span>{pendingApprovals.length===1?'An action needs your approval':`${pendingApprovals.length} actions need approval`}</span><button id="agent-review-approvals" onClick={()=>{followConversation.current=false;if(mobile)setReviewingApprovals(true);else{approvalRegion.current?.scrollIntoView({block:'start'});approvalRegion.current?.focus({preventScroll:true});}}}>Review {pendingApprovals.length===1?'approval':'approvals'}</button></div>}
     {canWrite?<form className="agent-composer" onSubmit={e=>{e.preventDefault();submit();}}>
      <ErrorNotice message={action.error}/>
      {mode==='turn'&&selectedProvider?.configured===false&&<p className="agent-composer-guidance">{selectedProvider.name} needs an API key before starting a turn. <Link to={`${rootPath}/${sessionId}/settings`}>Open session settings</Link></p>}
      <div className="agent-composer-box">
       <label className="sr-only" htmlFor="agent-input">Message the agent</label>
       <textarea id="agent-input" ref={textarea} rows={2} required maxLength={64000} value={message} readOnly={sending} placeholder={mode==='steer'?'Guide the current run…':mode==='queue'?'Add a message for the next turn…':'Message your agent…'} aria-describedby="agent-composer-hint" onCompositionStart={()=>{compositionActive.current=true;}} onCompositionEnd={()=>{compositionActive.current=false;}} onChange={e=>{setMessage(e.target.value);inputId.current=uuid();}} onKeyDown={e=>{if(compositionActive.current||e.nativeEvent.isComposing||e.nativeEvent.keyCode===229)return;if(e.key==='Enter'&&!e.shiftKey&&!mobile){e.preventDefault();if(!e.repeat)e.currentTarget.form?.requestSubmit();}}}/>
       <div className="agent-composer-controls"><label className="agent-mode-control"><span className="sr-only">Input mode</span><select aria-label="Input mode" value={mode} disabled={action.busy||sending} onChange={e=>setMode(e.target.value)}>{!active&&<option value="turn">New turn</option>}<option value="queue">Queue for next turn</option>{active&&<option value="steer">Steer current run</option>}</select></label><button className="primary agent-send" type="submit" disabled={sendDisabled}>{sending?'Sending…':mode==='steer'?'Send steering':mode==='queue'?'Queue message':'Send message'}<span aria-hidden="true">↑</span></button></div>
      </div>
      <div className="agent-composer-footer"><p id="agent-composer-hint"><span className="agent-desktop-input-hint">Enter to send · Shift+Enter for a new line</span><span className="agent-touch-input-hint">Enter for a new line · Use the send button to send</span></p><Link className="agent-composer-link" to={`${rootPath}/${sessionId}/settings`}>Costs &amp; remote execution</Link></div>
      {!modelLocked&&modelChanged&&<p className="agent-model-save-hint">Your selected model will be saved when you send.</p>}
     </form>:<p className="agent-readonly">You have view-only access to this conversation. Model and execution details are available in Settings.</p>}
    </div>
   </>:<div className="agent-no-session"><ErrorNotice message={action.error||session.error}/><Loading loading={!!sessionId&&session.loading}/>{sessionId&&!session.loading&&!session.error?<ErrorNotice message="This session is unavailable in this project."/>:!sessionId&&<div className="empty"><div className="agent-welcome-mark" aria-hidden="true">✦</div><h1>Your agent, ready to help</h1><p>Choose a conversation or use New session in the sidebar to ask questions, plan changes, and work with your project.</p><p className="muted">New sessions use your project's default model. No provider key or compute setup is needed to create one.</p></div>}</div>}
  </section>
 </main>;
}
function SessionSettings({base,session,catalog,loading,error,retry,provider,model,locked,checking,busy,changed,changeProvider,changeModel,saveModel,refresh}:{base:string;session:Session;catalog?:ModelCatalog;loading:boolean;error:string;retry:()=>void;provider:string;model:string;locked:boolean;checking:boolean;busy:boolean;changed:boolean;changeProvider:(value:string)=>void;changeModel:(value:string)=>void;saveModel:()=>Promise<void>;refresh:()=>Promise<void>}) {
 const {root,canWrite}=useProjectScope();const action=useAction();
 return <section className="agent-session-settings">
   <header className="agent-settings-page-header"><div><Link className="agent-back-link" to={`${root}/agent/${session.id}`}>← Back to agent chat</Link><div className="eyebrow">Session settings</div><h1>{session.title||'New session'}</h1><p className="muted">Choose the model and execution permissions for this conversation.</p></div></header>
   <ErrorNotice message={action.error}/>
   <div className="agent-settings-card"><ModelSelection session={session} catalog={catalog} loading={loading} error={error} retry={retry} provider={provider} model={model} locked={locked} checking={checking} busy={busy||action.busy} changed={changed} changeProvider={changeProvider} changeModel={changeModel} save={()=>void action.run(async()=>{await saveModel();await refresh();})}/></div>
   <div className="agent-settings-card"><PermissionSettings key={`${session.id}:${JSON.stringify(session.policy)}`} session={session} saved={refresh}/></div>
   <section className="agent-settings-card agent-workspace-settings"><h2>Workspace</h2><dl><dt>Repository</dt><dd>{session.repo||'Empty project'}</dd><dt>Workspace</dt><dd>{session.workspace_id||'Not provisioned'}</dd></dl><p className="muted">Remote coding requires a Buildr connection. Conversational inference only needs the selected provider.</p>{canWrite&&<div className="inline-actions"><button disabled={action.busy} onClick={()=>{const title=prompt('Session title',session.title);if(title)void action.run(async()=>{await api(`${base}/sessions/${session.id}`,'PATCH',{title});await refresh();});}}>Rename session</button><button disabled={action.busy} onClick={()=>void action.run(async()=>{await api(`${base}/sessions/${session.id}`,'PATCH',{archived:!session.archived});await refresh();})}>{session.archived?'Reopen session':'Archive session'}</button></div>}</section>
 </section>;
}
function ModelSelection({session,catalog,loading,error,retry,provider,model,locked,checking,busy,changed,changeProvider,changeModel,save}:{session:Session;catalog?:ModelCatalog;loading:boolean;error:string;retry:()=>void;provider:string;model:string;locked:boolean;checking:boolean;busy:boolean;changed:boolean;changeProvider:(value:string)=>void;changeModel:(value:string)=>void;save:()=>void}) {
 const {projectId,root,canWrite,admin}=useProjectScope();const selected=catalog?.providers.find(item=>item.id===provider);
 return <section className="model-selection" aria-labelledby="model-selection-heading">
  <h2 id="model-selection-heading">Session model</h2>
  {loading&&<p role="status" className="muted">Loading provider and model choices…</p>}
  <ErrorNotice message={error}/>{error&&<button disabled={busy} onClick={retry}>Retry model choices</button>}
  <div className="form-row">
   <label>Provider<select value={provider} disabled={!canWrite||locked||checking||busy||!catalog} onChange={e=>changeProvider(e.target.value)}>{!provider&&<option value="">Loading providers…</option>}{provider&&!catalog?.providers.some(item=>item.id===provider)&&<option value={provider}>{provider} (current)</option>}{catalog?.providers.map(item=><option key={item.id} value={item.id}>{item.name}</option>)}</select></label>
   <label>Model<select value={model} disabled={!canWrite||locked||checking||busy||!catalog} onChange={e=>changeModel(e.target.value)}>{!model&&<option value="">Loading models…</option>}{model&&!selected?.models.some(item=>item.id===model)&&<option value={model}>{model}{session.model===model?' (current)':''}</option>}{selected?.models.map(item=><option key={item.id} value={item.id}>{item.name}</option>)}</select></label>
  </div>
  {locked?<p className="muted">Model locked: this session has started. Use New session in the sidebar to choose another provider or model.</p>:<><p className="muted">You can change this selection until the first run or consumed provider context. Model availability depends on your provider account.</p>{checking&&<p role="status" className="muted">Checking whether this session has started…</p>}{canWrite&&<button disabled={busy||checking||!catalog||!provider||!model||!changed} onClick={save}>Save model</button>}</>}
  {selected&&<p role="status" className={selected.configured?'muted':'notice'}>{selected.configured?`${selected.name} connected. This does not guarantee access to every listed model.`:<>{selected.name} API key is not connected. {admin?native?<a href={`${serverOrigin()}/projects/${projectId}/admin`} target="_blank" rel="noreferrer">Open connection settings in your browser</a>:<Link to={root.startsWith('/bots/')?`${root}/connections`:`/projects/${projectId}/admin`}>Open connection settings</Link>:<>Ask a project admin to connect this provider.</>} You can save this session without a key; starting inference requires a connected provider.</>}</p>}
  <p className="muted">Conversational inference does not require Buildr. Remote coding tools require an active Buildr connection.</p>
 </section>;
}
const permissionFields=['allow_provision','allow_write','allow_shell','allow_publish','allow_public_preview'] satisfies (keyof Session['policy'])[];
function PermissionSettings({session,saved}:{session:Session;saved:()=>Promise<void>}){const {base,canWrite}=useProjectScope();const [policy,setPolicy]=useState(session.policy);const action=useAction();return <details><summary>Requested execution permissions</summary><ErrorNotice message={action.error}/><p className="muted">Requested permissions are not authorization. Project policy, membership, quotas, credential revocation and exact-action approvals still limit execution. Shell access permits arbitrary code and network access on the remote machine, never this host.</p>{permissionFields.map(field=><label className="check" key={field}><input type="checkbox" disabled={!canWrite} checked={policy[field]} onChange={e=>setPolicy(value=>({...value,[field]:e.target.checked}))}/>{field.replace('allow_','').replaceAll('_',' ')}</label>)}{canWrite&&<button disabled={action.busy} onClick={()=>void action.run(async()=>{await api(`${base}/sessions/${session.id}`,'PATCH',{policy});await saved();})}>Save requested permissions</button>}</details>;}
function TaskLink({taskId}:{taskId:string}){const {base,projectId}=useProjectScope();const note=useResource(`${base}/notes/${taskId}`,taskBoardSchema);const board=useResource(note.data?`${base}/boards/${note.data.note.board_id}`:null,linkedBoardSchema);return board.data?<Link to={`/projects/${board.data.board.project_id}/tasks/${board.data.board.id}?note=${taskId}`}>Open linked task</Link>:<span>Task {taskId}<ErrorNotice message={note.error||board.error}/></span>;}
