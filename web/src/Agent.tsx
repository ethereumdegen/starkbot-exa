import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { Link, useLocation, useParams } from 'react-router-dom';
import { z } from 'zod';
import { ApiError, api, position, uuid } from './transport';
import { approvalSchema, boardSchema, date, memberSchema, modelCatalogSchema, pendingSchema, planListSchema, pretty, runSchema, sessionReadSchema, sessionSchema, todoStateSchema, traceSchema, transcriptSchema, unresolvedOperationSchema, type Approval, type ApprovalResolution, type TodoPhase, type TraceEvent, type UnresolvedOperation } from './models';
import { API, ErrorNotice, Loading, SecondarySidebar, useAction, useBotScope, useDialogFocus, useMobileNavigation, useMountedNavigate, useResource, useWorkspace } from './state';
import { SessionSettings } from './AgentSettings';
import { AgentTranscript } from './AgentTranscript';
import { AgentApprovals } from './AgentApprovals';
import { AgentComposer } from './AgentComposer';
import { AgentSidePanel, type PanelTab } from './AgentSidePanel';
import { TodoHud } from './AgentTodo';
import { AgentUnresolved } from './AgentUnresolved';
import type { ToolContext } from './AgentTools';
import './Agent.css';
import { RunErrorNotice } from './ChatGPTPlan';
import { providerIssue } from './providerStatus';
import { secretsAwaitingOthers, waitingText } from './approvalSecrets';
const sessionsSchema=z.array(sessionSchema),runsSchema=z.array(runSchema),inputsSchema=z.array(pendingSchema),approvalsSchema=z.array(approvalSchema),membersSchema=z.array(memberSchema),readSchema=z.array(sessionReadSchema),unresolvedSchema=z.array(unresolvedOperationSchema);
const contextSchema=z.object({context:z.string().optional(),chatMessage:z.string().optional()});
const taskBoardSchema=z.object({note:z.object({board_id:z.string()})}),linkedBoardSchema=z.object({board:boardSchema});
const panelTabSchema=z.enum(['todo','review','plans','evidence']);
const childCallSchema=z.object({tool_call_id:z.string()});
export function AgentPage(){
 const {canWrite,me}=useWorkspace();const {bot,base,root}=useBotScope();const {sessionId}=useParams();const navigate=useMountedNavigate();const location=useLocation();const context=contextSchema.safeParse(location.state);
 const mobile=useMobileNavigation();
 const rootPath=`${root}/agent`;const settingsPage=location.pathname.endsWith('/settings');
 const sessions=useResource(`${base}/sessions?limit=100`,sessionsSchema,'bot',bot.id,'id');
 const reads=useResource(`${base}/sessions/read-state?limit=100`,readSchema,'bot',bot.id,'read-state');
 const session=useResource(sessionId?`${base}/sessions/${sessionId}`:null,sessionSchema,'session',sessionId);
 const valid=session.data?.id === sessionId && session.data?.bot_id === bot.id;
 const resourceId=valid?sessionId:undefined;
 const runs=useResource(resourceId?`${base}/sessions/${resourceId}/runs?limit=100`:null,runsSchema,'session',resourceId,'id');
 const transcript=useResource(resourceId?`${base}/sessions/${resourceId}/messages?tail=true&limit=100`:null,transcriptSchema,'session',resourceId,'tail');
 const inputs=useResource(resourceId?`${base}/sessions/${resourceId}/inputs`:null,inputsSchema,'session',resourceId);
 const todo=useResource(resourceId?`${base}/sessions/${resourceId}/todo`:null,todoStateSchema,'session',resourceId);
 const plans=useResource(resourceId?`${base}/sessions/${resourceId}/plans`:null,planListSchema,'session',resourceId);
 // Tool calls whose outcome was never confirmed: the user resolves them (Resolve) in the run status area.
 const unresolved=useResource(resourceId?`${base}/sessions/${resourceId}/unresolved`:null,unresolvedSchema,'session',resourceId);
 const members=useResource(`${API}/members`,membersSchema);
 const catalog=useResource(`${API}/models`,modelCatalogSchema);
 const [provider,setProvider]=useState(''),[model,setModel]=useState('');
 const [serverLocked,setServerLocked]=useState(false);
 useEffect(()=>setServerLocked(false),[sessionId]);
 useEffect(()=>{setProvider(session.data?.provider||catalog.data?.default_provider||'');setModel(session.data?.model||catalog.data?.default_model||'');},[session.data?.id,session.data?.provider,session.data?.model,catalog.data?.default_provider,catalog.data?.default_model]);
 const [archived,setArchived]=useState(false),[message,setMessage]=useState(''),[mode,setMode]=useState('turn'),[selectedRun,setSelectedRun]=useState(''),[diff,setDiff]=useState<unknown>();const action=useAction();const inputId=useRef(uuid());
 const [sending,setSending]=useState(false),[atBottom,setAtBottom]=useState(true);
 const [reviewingApprovals,setReviewingApprovals]=useState(false);
 const approvalRegion=useDialogFocus(mobile&&reviewingApprovals,()=>setReviewingApprovals(false),'agent-review-approvals');
 useEffect(()=>{setReviewingApprovals(false);},[sessionId,bot.id,mobile]);
 const panelKey=`starkbot.agent-panel:${bot.id}:${sessionId}`;
 const [panel,setPanelState]=useState<PanelTab|null>(null),[selectedPlan,setSelectedPlan]=useState<string>();
 // Restore the panel on desktop only: on mobile it is a full-screen dialog the user opens explicitly.
 useEffect(()=>{setPanelState(mobile?null:panelTabSchema.safeParse(localStorage.getItem(panelKey)).data||null);setSelectedPlan(undefined);},[panelKey]);
 const setPanel=(tab:PanelTab|null)=>{setPanelState(tab);if(tab)localStorage.setItem(panelKey,tab);else localStorage.removeItem(panelKey);};
 const textarea=useRef<HTMLTextAreaElement>(null),conversation=useRef<HTMLDivElement>(null);
 const compositionActive=useRef(false),sendingInput=useRef(false),followConversation=useRef(true),historyScroll=useRef<{height:number;top:number}|null>(null);
 useEffect(()=>{followConversation.current=true;historyScroll.current=null;setAtBottom(true);compositionActive.current=false;},[sessionId,bot.id]);
 const latest=runs.data?.slice().sort((a,b)=>a.created_at.localeCompare(b.created_at)).at(-1);const active=latest&&['queued','running','awaiting_input'].includes(latest.status)?latest:undefined;const runId=selectedRun||latest?.id;
 const approvals=useResource(resourceId&&runId?`${base}/runs/${runId}/approvals?limit=100`:null,approvalsSchema,'session',resourceId,'id');const trace=useResource(panel==='evidence'&&resourceId&&runId?`${base}/runs/${runId}/trace?limit=100`:null,traceSchema,'session',resourceId,'id');
 // Live subagent activity: only while a run is active and the transcript delegates to `task`.
 const delegating=!!active&&!!transcript.data?.some(entry=>entry.tool_calls.some(call=>call.name==='task'));
 const liveTrace=useResource(resourceId&&delegating?`${base}/runs/${active.id}/trace?limit=1000`:null,traceSchema,'session',resourceId);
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
 const refresh=async()=>{await Promise.all([session.refresh(),sessions.refresh(),runs.refresh(),transcript.refresh(),inputs.refresh(),approvals.refresh(),todo.refresh(),plans.refresh(),unresolved.refresh()]);};
 useEffect(()=>{setMessage(context.success?context.data.context||'':'');setSelectedRun('');setDiff(undefined);inputId.current=uuid();},[sessionId,bot.id]);
 useEffect(()=>{setMode(active?'queue':'turn');},[active?.id]);
 useEffect(()=>{if(!active)return;const timer=window.setInterval(()=>void Promise.all([runs.refresh(),transcript.refresh(),approvals.refresh(),inputs.refresh(),unresolved.refresh()]).catch(()=>{}),4000);return()=>clearInterval(timer);},[active?.id]);
 useEffect(()=>{if(!resourceId)return;let live=true;const mark=async()=>{if(document.visibilityState!=='visible')return;const read=await api(`${base}/sessions/${resourceId}/read`,'GET',undefined,undefined,sessionReadSchema);if(read.position===read.head)return;await transcript.refresh();if(live){await api(`${base}/sessions/${resourceId}/read`,'POST',{position:read.head});await reads.refresh();}};void mark().catch(()=>{});const timer=window.setInterval(()=>void mark().catch(()=>{}),3000);return()=>{live=false;clearInterval(timer);};},[resourceId,base]);
 const create=()=>void action.run(async()=>{const created=await api(`${base}/sessions`,'POST',{},undefined,sessionSchema);navigate(`${rootPath}/${created.id}`,{state:context.success?context.data:null});await sessions.refresh();});
 useEffect(()=>{if(sessionId||sessions.loading)return;const existing=sessions.data?.find(item=>!item.archived)||sessions.data?.[0];if(existing){navigate(`${rootPath}/${existing.id}`,{replace:true});}else if(canWrite&&!action.busy){void action.run(async()=>{const created=await api(`${base}/sessions`,'POST',{},undefined,sessionSchema);navigate(`${rootPath}/${created.id}`,{replace:true});await sessions.refresh();});}},[sessionId,sessions.loading,sessions.data?.length,canWrite,base,rootPath,navigate]);
 const modelLocked=serverLocked||!!session.data?.run_status||!!runs.data?.length||!!transcript.data?.length;
 const modelChecking=runs.loading||transcript.loading||!!runs.error||!!transcript.error;
 useEffect(()=>{if(modelLocked){setProvider(session.data?.provider||'');setModel(session.data?.model||'');}},[modelLocked,session.data?.provider,session.data?.model]);
 const modelReady=!!provider&&!!model;
 const modelChanged=provider!==session.data?.provider||model!==session.data?.model;
 const saveModel=async()=>{
  if(!modelReady)throw new Error('Wait for the model choices to load.');
  try{await api(`${base}/sessions/${sessionId}`,'PATCH',{provider,model});}
  catch(reason){if(reason instanceof ApiError&&reason.status===409)setServerLocked(true);throw reason;}
 };
 const pendingApprovals=approvals.data?.filter(approval=>approval.status==='pending')||[];
 const pendingPlan=pendingApprovals.find(approval=>approval.tool_call.name==='propose_plan');
 // Approvals injecting someone else's secret wait for that owner; the alert never asks this user for them.
 const waitingApprovals=pendingApprovals.filter(approval=>secretsAwaitingOthers(approval.binding,me.user.id).length>0);
 const yours=pendingApprovals.length-waitingApprovals.length;
 const approvalAlert=pendingPlan?pendingApprovals.length===1?'A plan is ready for your review':`A plan and ${pendingApprovals.length-1} more ${pendingApprovals.length===2?'action need':'actions need'} review`
  :!waitingApprovals.length?pendingApprovals.length===1?'An action needs your approval':`${pendingApprovals.length} actions need approval`
  :!yours?waitingApprovals.length===1?waitingText(secretsAwaitingOthers(waitingApprovals[0].binding,me.user.id)):`${waitingApprovals.length} actions are waiting for their secrets' owners`
  :`${yours} ${yours===1?'action needs':'actions need'} your approval; ${waitingApprovals.length} waiting for their secrets' owners`;
 const planList=plans.data||[];
 const panelTab=panel==='review'&&!pendingPlan?'todo':panel==='plans'&&!planList.length?'todo':panel;
 const planMode=session.data?.mode==='plan';
 // Open a newly proposed plan for review on desktop (once per approval).
 const reviewed=useRef(new Set<string>());
 useEffect(()=>{if(!pendingPlan||reviewed.current.has(pendingPlan.id))return;reviewed.current.add(pendingPlan.id);if(!mobile)setPanel('review');},[pendingPlan?.id]);
 const issue=providerIssue(catalog.data,provider,modelLocked);
 const sendDisabled=action.busy||sending||!message.trim()||!modelReady||(modelChanged&&modelChecking)||(mode==='turn'&&!!issue);
 // Before the first run: move this session to a usable provider in one click.
 const switchProvider=issue?.switchTo&&!modelChecking?()=>{const target=issue.switchTo!;void action.run(async()=>{try{await api(`${base}/sessions/${sessionId}`,'PATCH',{provider:target.id,model:target.model});}catch(reason){if(reason instanceof ApiError&&reason.status===409)setServerLocked(true);throw reason;}setProvider(target.id);setModel(target.model);await session.refresh();});}:undefined;
 const submit=()=>{
  if(!canWrite||!valid||sendDisabled||sendingInput.current||compositionActive.current)return;
  sendingInput.current=true;setSending(true);
  void action.run(async()=>{
   if(!modelReady)throw new Error('Wait for the model choices to load.');
   if(mode==='turn'&&issue)throw new Error(issue.reason);
   if(modelChanged){if(modelLocked)throw new Error('The model is locked after a session starts. Create a new session to change it.');if(modelChecking)throw new Error('Wait while the session start state is checked.');await saveModel();}
   const path=mode==='queue'?`sessions/${sessionId}/inputs`:mode==='steer'?`runs/${active?.id}/steer`:`sessions/${sessionId}/messages`;
   await api(`${base}/${path}`,'POST',{message,command_id:inputId.current});
   setMessage('');inputId.current=uuid();followConversation.current=true;setAtBottom(true);await refresh();
  }).finally(()=>{sendingInput.current=false;setSending(false);textarea.current?.focus({preventScroll:true});});
 };
 const toggleMode=()=>{if(!valid||!canWrite||active||action.busy)return;void action.run(async()=>{await api(`${base}/sessions/${sessionId}`,'PATCH',{mode:planMode?'default':'plan'});await session.refresh();});};
 const toggleModeRef=useRef(toggleMode);toggleModeRef.current=toggleMode;
 const autoMode=!!session.data?.auto_approve;
 const toggleAuto=()=>{if(!valid||!canWrite||action.busy)return;void action.run(async()=>{await api(`${base}/sessions/${sessionId}`,'PATCH',{auto_approve:!autoMode});await session.refresh();});};
 useEffect(()=>{const keydown=(event:KeyboardEvent)=>{if(event.altKey&&event.shiftKey&&!event.ctrlKey&&!event.metaKey&&event.code==='KeyP'){event.preventDefault();toggleModeRef.current();}};window.addEventListener('keydown',keydown);return()=>window.removeEventListener('keydown',keydown);},[]);
 const resolve=async(approval:Approval,resolution:ApprovalResolution)=>{await api(`${base}/approvals/${approval.id}/resolve`,'POST',resolution);await refresh();};
 const resolveOperation=(operation:UnresolvedOperation,outcome:'not_applied'|'applied')=>void action.run(async()=>{await api(`${base}/runs/${operation.run_id}/resolve`,'POST',{tool_call_id:operation.tool_call_id,outcome});await refresh();});
 const saveTodo=async(phases:TodoPhase[],revision:number)=>{
  const cleaned=phases.map(phase=>({name:phase.name.trim(),tasks:phase.tasks.map(task=>({content:task.content.trim(),status:task.status,...(task.status==='blocked'&&task.blocker?.trim()?{blocker:task.blocker.trim()}:{})}))}));
  try{todo.setData(await api(`${base}/sessions/${sessionId}/todo`,'PUT',{phases:cleaned,expected_revision:revision},undefined,todoStateSchema));}
  catch(reason){if(reason instanceof ApiError&&reason.status===409)await todo.refresh().catch(()=>{});throw reason;}
 };
 const openPlanApproval=(approval:Approval)=>{setReviewingApprovals(false);if(approval.status==='pending')setPanel('review');else{setSelectedPlan(approval.id);setPanel('plans');}};
 const loadTaskTrace=async(callId:string)=>{
  // Scan runs newest-first for the one whose trace holds this task's child tool events.
  const prefix=`${callId}:child:`;
  for(const run of runs.data?.slice().sort((a,b)=>b.created_at.localeCompare(a.created_at))||[]){
   const events:TraceEvent[]=[];
   for(let after:string|number|undefined;;){
    const page=await api(`${base}/runs/${run.id}/trace?limit=1000${after===undefined?'':`&after=${after}`}`,'GET',undefined,undefined,traceSchema);
    events.push(...page);
    if(page.length<1000)break;
    after=page[page.length-1].id;
   }
   if(events.some(event=>event.kind.startsWith('task_tool_')&&childCallSchema.safeParse(event.data).data?.tool_call_id.startsWith(prefix)))return events;
  }
  return [];
 };
 const toolContext:ToolContext={plans:planList,liveTrace:liveTrace.data||[],loadTaskTrace,openPlan:callId=>{
  if(pendingPlan?.tool_call.id===callId){setPanel('review');return;}
  const plan=planList.find(item=>item.call_id===callId);setSelectedPlan(plan?.approval_id);setPanel(planList.length?'plans':'todo');
 }};
 return <main className={`workspace split agent-workspace${settingsPage?' agent-settings-route':''}${planMode?' agent-plan-mode':''}`}>
  <SecondarySidebar label="Agent sessions">
   <div className="section-title"><h2>Agent sessions</h2></div>
   {canWrite&&<button className="primary agent-new-session" disabled={action.busy} onClick={create}>New session</button>}
   <details className="agent-session-filters"><summary>Session filters</summary><label className="check"><input type="checkbox" checked={archived} onChange={e=>setArchived(e.target.checked)}/>Include archived</label></details>
   <ErrorNotice message={sessions.error||reads.error}/>
   {sessions.data?.filter(item=>item.bot_id===bot.id&&(archived||!item.archived)).map(item=><Link aria-current={item.id===sessionId?'page':undefined} className={`resource-link ${item.id===sessionId?'selected':''}`} key={item.id} to={`${rootPath}/${item.id}`}><strong>{item.title||'Untitled session'}</strong><small>{item.provider||catalog.data?.default_provider||'Saved draft'} · {date(item.updated_at||item.created_at)}<br/>By {members.data?.find(member=>member.id===item.user_id)?.display_name||item.user_id||'Teammate'}</small><span className="badge">{position(reads.data?.find(read=>read.session_id===item.id)?.unread||'0')>0n?'Unread updates':item.archived?'Archived':item.mode==='plan'?'Plan mode':item.run_status||'No runs'}</span></Link>)}
   {sessions.hasMore&&<button disabled={action.busy} onClick={()=>void action.run(async()=>{await Promise.all([sessions.loadMore(),reads.loadMore()]);})}>Load more sessions</button>}
  </SecondarySidebar>
  <section className="main-panel agent-main">
   {valid&&session.data?<>
    <header className="agent-header">
     <div className="agent-heading"><h1>{session.data.title||'New session'}{planMode&&<span className="agent-plan-badge">Plan mode</span>}</h1><div className="agent-header-meta"><span>{session.data.archived?'Archived conversation':'Agent conversation'}</span>{session.data.task_id&&<TaskLink taskId={session.data.task_id}/>}</div></div>
     <div className="agent-header-actions">
      <button id="agent-evidence-toggle" type="button" className="agent-icon-toggle" aria-pressed={panelTab==='evidence'} aria-controls="agent-side-panel" aria-label="Remote evidence and run history" title="Remote evidence and run history" onClick={()=>setPanel(panelTab==='evidence'?null:'evidence')}><svg viewBox="0 0 24 24" width="16" height="16" aria-hidden="true" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round"><path d="M3 12h4l3-8 4 16 3-8h4"/></svg></button>
      <button id="agent-plan-toggle" type="button" className="agent-plan-toggle" aria-pressed={planMode} aria-keyshortcuts="Alt+Shift+P" disabled={!canWrite||!!active||action.busy} title={!canWrite?'Only members with write access can change plan mode.':active?'Plan mode can’t change while a run is active.':planMode?'Leave plan mode (Alt+Shift+P)':'Plan before changing anything: read-only exploration ending in a plan for your review (Alt+Shift+P)'} onClick={toggleMode}>Plan</button>
      <button id="agent-auto-toggle" type="button" className="agent-plan-toggle" aria-pressed={autoMode} disabled={!canWrite||action.busy} title={!canWrite?'Only members with write access can change auto mode.':autoMode?'Leave auto mode: ask again for actions workspace policy does not grant':'Auto mode: run the permissions this session requests (Settings) without asking, approved as you. Creating a GitHub repository, plan review and adopting another session’s changes still ask.'} onClick={toggleAuto}>Auto</button>
      <button id="agent-panel-toggle" type="button" className="agent-panel-toggle" aria-expanded={!!panelTab&&panelTab!=='evidence'} aria-controls="agent-side-panel" onClick={()=>setPanel(panelTab&&panelTab!=='evidence'?null:pendingPlan?'review':'todo')}>Todo &amp; plans</button>
      <Link className="button agent-icon-toggle" aria-label="Session settings" title="Session settings" aria-current={settingsPage?'page':undefined} to={`${rootPath}/${sessionId}/settings`}><svg viewBox="0 0 24 24" width="16" height="16" aria-hidden="true" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06A1.65 1.65 0 0 0 4.68 15a1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06A1.65 1.65 0 0 0 9 4.68a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06A1.65 1.65 0 0 0 19.4 9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/></svg></Link>
     </div>
    </header>
    {settingsPage&&valid&&session.data&&<SessionSettings session={session.data} catalog={catalog.data} loading={catalog.loading} error={catalog.error} retry={()=>void action.run(catalog.refresh)} provider={provider} model={model} locked={modelLocked} checking={modelChecking} busy={action.busy} changed={modelChanged} changeProvider={value=>{setProvider(value);setModel(catalog.data&&value===catalog.data.default_provider?catalog.data.default_model:catalog.data?.providers.find(item=>item.id===value)?.models[0]?.id||'');}} changeModel={setModel} saveModel={saveModel} refresh={refresh}/>}
    <div className="agent-conversation-region">
     <div className="agent-conversation" ref={conversation} tabIndex={0} aria-label="Agent conversation" onScroll={e=>{const region=e.currentTarget;const nearBottom=region.scrollHeight-region.scrollTop-region.clientHeight<80;followConversation.current=nearBottom;setAtBottom(nearBottom);}}>
      <div className="agent-conversation-column">
       <ErrorNotice message={session.error||runs.error||transcript.error||inputs.error||approvals.error}/>
       <Loading loading={transcript.loading}/>
       {transcript.hasMore&&<button className="agent-history-button" disabled={action.busy} onClick={()=>void action.run(async()=>{const region=conversation.current;if(region){historyScroll.current={height:region.scrollHeight,top:region.scrollTop};followConversation.current=false;}try{await transcript.loadMore();}catch(reason){historyScroll.current=null;throw reason;}})}>Load earlier transcript</button>}
       {!transcript.loading&&!transcript.error&&!transcript.data?.length&&<div className="agent-welcome"><div className="agent-welcome-mark" aria-hidden="true">✦</div><h2>{planMode?'What should we plan?':'What would you like to work on?'}</h2><p>{planMode?'Plan mode explores read-only and ends with a plan for your review. Nothing changes until you approve it.':'Ask a question, plan a change, or give your agent a task. This conversation is shared with your team.'}</p><span>{modelLocked?'Continue with this session’s saved model.':'Choose your model and permissions in Settings, or just start a conversation.'}</span></div>}
       {transcript.data&&<AgentTranscript entries={transcript.data} members={members.data||[]} context={toolContext}/>}
       <RunErrorNotice message={latest?.error}/>
       {!!approvals.data?.length&&<AgentApprovals approvals={approvals.data} region={approvalRegion} dialog={mobile&&reviewingApprovals} closeDialog={()=>setReviewingApprovals(false)} error={action.error} busy={action.busy} canWrite={canWrite} userId={me.user.id} run={task=>void action.run(task)} resolve={resolve} openPlan={openPlanApproval}/>}
       {!!inputs.data?.length&&<section className="agent-queued" aria-label="Queued inputs"><h2>Queued for the next turn</h2>{inputs.data.map(input=><article key={input.id}><p>{input.message}</p><div><small>{members.data?.find(member=>member.id===input.user_id)?.display_name||input.user_id} · {date(input.created_at)}</small>{canWrite&&<button disabled={action.busy} onClick={()=>void action.run(async()=>{await api(`${base}/sessions/${sessionId}/inputs/${input.id}`,'DELETE');await inputs.refresh();})}>Remove queued input</button>}</div></article>)}</section>}
      </div>
     </div>
     {!atBottom&&<button className="agent-jump-latest" onClick={()=>{const region=conversation.current;if(region)region.scrollTop=region.scrollHeight;followConversation.current=true;setAtBottom(true);}}>Jump to latest</button>}
    </div>
    <div className="agent-bottom">
     <TodoHud phases={todo.data?.phases||[]} open={panelTab==='todo'} onOpen={()=>setPanel(panelTab==='todo'?null:'todo')}/>
     {!!unresolved.data?.length&&<AgentUnresolved operations={unresolved.data} canWrite={canWrite} busy={action.busy} resolve={resolveOperation}/>}
     {latest&&<div className="agent-run-status"><span className={`agent-status-dot${active?' agent-status-active':''}`} aria-hidden="true"/><span role="status">{latest.status.replaceAll('_',' ')}</span><span className="agent-token-usage">{latest.usage.input_tokens.toLocaleString()} in / {latest.usage.output_tokens.toLocaleString()} out</span>{canWrite&&<details className="agent-run-actions"><summary>Run actions</summary><div><button className="agent-run-actions-close" type="button" onClick={event=>{const details=event.currentTarget.closest('details');if(details){details.open=false;details.querySelector('summary')?.focus({preventScroll:true});}}}>Close run actions</button><button disabled={action.busy} title="Settle unconfirmed operations from remote evidence: known jobs, file writes (read back) and pull requests (re-issued once; never duplicated)" onClick={()=>void action.run(async()=>{await api(`${base}/runs/${latest.id}/reconcile`,'POST',{});await refresh();})}>Reconcile remote operations</button>{active&&<button disabled={action.busy} onClick={()=>{if(confirm('Stop new agent work? Existing remote jobs may still run.'))void action.run(async()=>{await api(`${base}/runs/${active.id}/cancel`,'POST',{});await refresh();});}}>Cancel new work</button>}</div></details>}</div>}
     {!!pendingApprovals.length&&<div className="agent-approval-alert" role="status"><span>{approvalAlert}</span><button id="agent-review-approvals" onClick={()=>{followConversation.current=false;if(pendingPlan&&pendingApprovals.length===1){setPanel('review');return;}if(mobile)setReviewingApprovals(true);else{approvalRegion.current?.scrollIntoView({block:'start'});approvalRegion.current?.focus({preventScroll:true});}}}>{pendingPlan&&pendingApprovals.length===1?'Review plan':`Review ${pendingApprovals.length===1?'approval':'approvals'}`}</button></div>}
     {session.data.archived?<div className="agent-archived" role="status"><ErrorNotice message={action.error}/><p>This conversation is archived.{canWrite?' Unarchive it to continue.':''}</p>{canWrite&&<button disabled={action.busy} onClick={()=>void action.run(async()=>{await api(`${base}/sessions/${sessionId}`,'PATCH',{archived:false});await refresh();})}>Unarchive session</button>}</div>:canWrite?<AgentComposer message={message} change={value=>{setMessage(value);inputId.current=uuid();}} mode={mode} setMode={setMode} runActive={!!active} planMode={planMode} sending={sending} busy={action.busy} sendDisabled={sendDisabled} submit={submit} textarea={textarea} compositionActive={compositionActive} mobile={mobile} error={action.error} providerIssue={mode==='turn'?issue?.reason:undefined} switchProvider={mode==='turn'&&issue?.switchTo&&switchProvider?{name:issue.switchTo.name,run:switchProvider}:undefined} settingsPath={`${rootPath}/${sessionId}/settings`} model={model} planUsage={provider==='chatgpt'&&!issue} modelSaveHint={!modelLocked&&modelChanged} skillsPath={`${base}/sessions/${sessionId}/skills`}/>:<p className="agent-readonly">You have view-only access to this conversation. Model and execution details are available in Settings.</p>}
    </div>
   </>:<div className="agent-no-session"><ErrorNotice message={action.error||session.error}/><Loading loading={!!sessionId&&session.loading}/>{sessionId&&!session.loading&&!session.error?<ErrorNotice message="This session is unavailable for this bot."/>:!sessionId&&<div className="empty"><div className="agent-welcome-mark" aria-hidden="true">✦</div><h1>Your agent, ready to help</h1><p>Choose a conversation or use New session in the sidebar to ask questions, plan changes, and work with your team.</p><p className="muted">New sessions use the workspace's default model. No provider key or compute setup is needed to create one.</p></div>}</div>}
  </section>
  {valid&&!settingsPage&&panelTab&&<AgentSidePanel key={sessionId} tab={panelTab} setTab={setPanel} close={()=>setPanel(null)} mobile={mobile} todo={todo.data} todoError={todo.error} plans={planList} review={pendingPlan} selectedPlan={selectedPlan} selectPlan={setSelectedPlan} canWrite={canWrite} runActive={!!active} saveTodo={saveTodo} resolve={resolve} evidence={<section className="agent-evidence"><label>Run<select value={runId||''} onChange={e=>setSelectedRun(e.target.value)}>{runs.data?.map(run=><option key={run.id} value={run.id}>{date(run.created_at)} · {run.status}</option>)}</select></label><button disabled={action.busy} onClick={()=>void action.run(async()=>setDiff(await api(`${base}/sessions/${sessionId}/diff`)))}>Fetch current diff</button>{diff!==undefined&&<pre>{pretty(diff)}</pre>}{latest?.remote_job!==undefined&&<pre>{pretty(latest.remote_job)}</pre>}<ErrorNotice message={trace.error}/>{trace.data?.map(event=><details key={event.id}><summary>{event.kind} · {date(event.created_at)}</summary><pre>{pretty(event.data)}</pre></details>)}{trace.hasMore&&<button disabled={action.busy} onClick={()=>void action.run(trace.loadMore)}>Load more evidence</button>}{runs.hasMore&&<button disabled={action.busy} onClick={()=>void action.run(runs.loadMore)}>Load more runs</button>}{approvals.hasMore&&<button disabled={action.busy} onClick={()=>void action.run(approvals.loadMore)}>Load more approvals</button>}<p className="muted">Only verified remote results and exit statuses prove completion. Cancelling does not kill a remote process.</p></section>}/>}
 </main>;
}
function TaskLink({taskId}:{taskId:string}){const note=useResource(`${API}/notes/${taskId}`,taskBoardSchema);const board=useResource(note.data?`${API}/boards/${note.data.note.board_id}`:null,linkedBoardSchema);return board.data?<Link to={`/tasks/${board.data.board.id}?note=${taskId}`}>Open linked task</Link>:<span>Task {taskId}<ErrorNotice message={note.error||board.error}/></span>;}
