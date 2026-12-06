import { useEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { z } from 'zod';
import { api, native, serverOrigin } from './transport';
import { date, type Integration } from './models';
import { API, ErrorNotice, useAction, useDialogFocus, useWorkspace } from './state';
import { CALLBACK_PREFIX, MANAGE_USAGE_URL, PASTE_INSTRUCTIONS, chatgptMetadata, chatgptStartSchema, looksLikeCallback, mentionsManageUsage } from './chatgptPlanHelpers';

const disconnectSchema = z.object({message:z.string()}).nullable();

/** "Using ChatGPT plan" with the Manage usage link, near the model selector or composer. */
export function PlanUsage() {
  return <p className="plan-usage" role="status">Using ChatGPT plan · <a href={MANAGE_USAGE_URL} target="_blank" rel="noreferrer">Manage usage</a></p>;
}

/** A run error; ChatGPT plan usage-limit errors get Manage usage as the primary action. */
export function RunErrorNotice({message}:{message?:string|null}) {
  if (!message) return null;
  return <><ErrorNotice message={message}/>{mentionsManageUsage(message)&&<p className="plan-usage-limit"><a className="button primary" href={MANAGE_USAGE_URL} target="_blank" rel="noreferrer">Manage usage</a> The limit can apply to the whole ChatGPT plan or to starkbot only.</p>}</>;
}

/** Admin › Connections: connect, show, reconnect and disconnect the instance's ChatGPT plan. */
export function ChatGPTPlanCard({connection,ready,changed}:{connection?:Integration;ready:boolean;changed:()=>Promise<void>}) {
  const {admin}=useWorkspace();const canManage=admin&&!native;const action=useAction();
  const [pending,setPending]=useState<z.infer<typeof chatgptStartSchema>&{newAccount:boolean}|null>(null);
  // A Finish that failed used up its attempt: offer a fresh start (same account choice) instead of the stale form.
  const [restart,setRestart]=useState<{newAccount:boolean}|null>(null);
  const [callback,setCallback]=useState('');const [welcome,setWelcome]=useState(false);const [notice,setNotice]=useState('');
  const failure=useRef<HTMLDivElement>(null);
  // Inert background while the welcome is open; declared first so focus returns after it is lifted.
  useEffect(()=>{if(!welcome)return;const root=document.getElementById('root');root?.setAttribute('inert','');return()=>root?.removeAttribute('inert');},[welcome]);
  const welcomeDialog=useDialogFocus(welcome,()=>setWelcome(false),'chatgpt-plan-heading');
  useEffect(()=>{if(restart&&action.error){failure.current?.scrollIntoView({block:'center'});failure.current?.focus({preventScroll:true});}},[restart,action.error]);
  const meta=chatgptMetadata(connection?.metadata);const needsReconnect=meta.status==='needs_reconnect';
  const status=!ready?'Connection status unavailable':!connection?'Not connected':needsReconnect?'Needs re-connection':'Using ChatGPT plan';
  const begin=(newAccount:boolean)=>void action.run(async()=>{
    const started=await api(`${API}/integrations/chatgpt/start`,'POST',{new_account:newAccount},undefined,chatgptStartSchema);
    setPending({...started,newAccount});setRestart(null);setCallback('');setNotice('');
    window.open(started.authorize_url,'_blank','noopener,noreferrer');
  });
  const finish=()=>void action.run(async()=>{
    try{await api(`${API}/integrations/chatgpt/complete`,'POST',{callback_url:callback.trim()});}
    catch(reason){if(pending)setRestart({newAccount:pending.newAccount});setPending(null);setCallback('');throw reason;}
    // The confirmation appears once, after the first sign-in of a new registration.
    setWelcome(pending?.registration==='new');setPending(null);setCallback('');await changed();
  });
  const disconnect=()=>{
    if(!connection||!confirm('Disconnect the ChatGPT plan? Runs on it stop, and starkbot ends its session with OpenAI. Existing runs never switch to an API key.'))return;
    void action.run(async()=>{
      const result=disconnectSchema.safeParse(await api(`${API}/integrations/${connection.id}`,'DELETE'));
      setNotice(result.success&&result.data?result.data.message:'Disconnected. Connect again any time with Continue with ChatGPT.');
      await changed();
    });
  };
  const button=(label:string,newAccount=false,primary=true)=><button type="button" className={primary?'chatgpt-button':undefined} disabled={action.busy||!ready} onClick={()=>begin(newAccount)}>{label}</button>;
  return <article className="settings-card integration-card chatgpt-plan-card" data-provider="chatgpt">
    <h2 id="chatgpt-plan-heading" tabIndex={-1}>Use your ChatGPT plan</h2>
    <p>Complete eligible AI requests with the usage included in a ChatGPT plan (or its credits) instead of an OpenAI API key. Sessions can choose the ChatGPT plan as their provider; while it is connected it is the default for new sessions. Every teammate's runs on it draw from the connected account's plan.</p>
    <p className="badge" role="status">{status}</p>
    <div ref={failure} tabIndex={-1}><ErrorNotice message={action.error}/>{restart&&canManage&&action.error&&<p className="inline-actions">That sign-in can't be used again. {connection?button('Start again with ChatGPT',restart.newAccount):'Start again with Continue with ChatGPT below.'}</p>}</div>{notice&&<p className="notice" role="status">{notice}</p>}
    {connection&&<section className="chatgpt-account">
      <h3>{meta.name||meta.email||'ChatGPT account'}</h3>
      {meta.name&&meta.email&&<p>{meta.email}</p>}
      <p className="muted">Connected {date(connection.created_at)}{meta.models.length?` · ${meta.models.length} plan model${meta.models.length===1?'':'s'}`:''}</p>
      {needsReconnect?<p className="notice error" role="alert">Reconnect ChatGPT{meta.status_reason?` (${meta.status_reason})`:''}. Runs on the ChatGPT plan stop until an admin continues with ChatGPT again.</p>:<PlanUsage/>}
      {canManage&&<div className="inline-actions">{needsReconnect&&button('Continue with ChatGPT')}{button('Use a different ChatGPT account',true,false)}<button type="button" className="danger" disabled={action.busy} onClick={disconnect}>Disconnect ChatGPT</button></div>}
    </section>}
    {!connection&&canManage&&button('Continue with ChatGPT')}
    {pending&&canManage&&<form className="chatgpt-paste" aria-label="Finish connecting ChatGPT" onSubmit={e=>{e.preventDefault();finish();}}>
      <p><strong>{PASTE_INSTRUCTIONS}</strong></p>
      <p className="muted">A ChatGPT sign-in tab should have opened (<a href={pending.authorize_url} target="_blank" rel="noreferrer">open it again</a>). This sign-in expires {date(pending.expires_at)}.</p>
      <label>Address from the address bar<input autoComplete="off" spellCheck={false} placeholder={`${CALLBACK_PREFIX}?code=…`} value={callback} onChange={e=>setCallback(e.target.value)}/></label>
      {callback.trim()&&!looksLikeCallback(callback)&&<p className="notice" role="status">That isn't the address yet: copy the whole address that starts with {CALLBACK_PREFIX}?</p>}
      <div className="inline-actions"><button className="primary" disabled={action.busy||!looksLikeCallback(callback)}>Finish connecting</button><button type="button" disabled={action.busy} onClick={()=>{setPending(null);setCallback('');}}>Cancel</button></div>
    </form>}
    {native&&admin&&<p className="notice">Connect the ChatGPT plan in a browser: <a href={`${serverOrigin()}/admin/connections`} target="_blank" rel="noreferrer">Admin › Connections</a>.</p>}
    {!admin&&!connection&&<p className="muted">Ask an admin to connect a ChatGPT plan.</p>}
    <p className="muted">Usage counts against the plan's limits, including any limit set for starkbot in ChatGPT settings.</p>
    {welcome&&createPortal(<div className="modal-backdrop"><section ref={welcomeDialog} tabIndex={-1} className="modal chatgpt-welcome" role="dialog" aria-modal="true" aria-labelledby="chatgpt-welcome-title">
      <h2 id="chatgpt-welcome-title">You're using your ChatGPT plan</h2>
      <p>Eligible AI requests from this workspace's bots now use the connected ChatGPT plan, including your teammates' runs. You can review usage and manage starkbot's access in ChatGPT settings.</p>
      <div className="inline-actions"><button className="primary" onClick={()=>setWelcome(false)}>Got it</button><a className="button" href={MANAGE_USAGE_URL} target="_blank" rel="noreferrer">Manage usage</a></div>
    </section></div>,document.body)}
  </article>;
}
