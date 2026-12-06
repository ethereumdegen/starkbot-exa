import { useCallback, useEffect, useRef, useState, type CSSProperties, type ReactNode } from 'react';
import { BrowserRouter, Link, Navigate, NavLink, Route, Routes, useLocation, useNavigate, useParams } from 'react-router-dom';
import { z } from 'zod';
import { ApiError, api, disconnect, errorText, native, nativeConnect, setCsrf, setSession, setSessionHandlers } from './transport';
import { meSchema, botSchema, type Bot, type Me } from './models';
import { API, BotProvider, ErrorNotice, Loading, WorkspaceConnection, WorkspaceProvider, useAction, useDialogFocus, useMobileNavigation, useResource, useWorkspace } from './state';
import { ChatPage } from './Chat';
import { AgentPage } from './Agent';
import { BoardsPage } from './Boards';
import { AccountPage, AdminPage, BotApiKeys, BotConnections } from './Settings';
import { BotOverview, BotPicker, BotSettings, BotUnavailable } from './Bots';
import { SecretsPage } from './Secrets';
import { SkillsPage } from './Skills';
import { BotSkillsPage } from './BotSkills';
import { EvalsPage } from './Evals';
export function App() { return <BrowserRouter><IdentityApp/></BrowserRouter>; }
function IdentityApp() {
  const [me,setMe]=useState<Me|null>(null);const [loading,setLoading]=useState(true);const [error,setError]=useState('');
  useEffect(()=>{
    const viewport=window.visualViewport;const root=document.documentElement;let frame=0;
    const update=()=>{cancelAnimationFrame(frame);frame=requestAnimationFrame(()=>{
      // Pinch zoom changes the visual viewport too; never resize the app around a zoom gesture.
      if(viewport&&Math.abs(viewport.scale-1)>.01)return;
      root.style.setProperty('--app-viewport-height',`${Math.round(viewport?.height||window.innerHeight)}px`);
      root.style.setProperty('--app-viewport-top',`${Math.round(viewport?.offsetTop||0)}px`);
    });};
    update();viewport?.addEventListener('resize',update);viewport?.addEventListener('scroll',update);window.addEventListener('resize',update);
    return()=>{cancelAnimationFrame(frame);viewport?.removeEventListener('resize',update);viewport?.removeEventListener('scroll',update);window.removeEventListener('resize',update);root.style.removeProperty('--app-viewport-height');root.style.removeProperty('--app-viewport-top');};
  },[]);
  const navigate=useNavigate();const location=useLocation();const here=useRef('');here.current=location.pathname+location.search;
  const retry=useRef<{timer?:number;attempt:number}>({attempt:0});
  // Only a 401 signs the tab out; any other `/me` failure keeps the workspace (and unsent drafts) and retries.
  const refresh=useCallback(async()=>{
    clearTimeout(retry.current.timer);retry.current.timer=undefined;
    try{const identity=await api(`${API}/me`,'GET',undefined,undefined,meSchema);setCsrf(identity.csrf_token||undefined);setSession(identity.user.id);setMe(identity);setError('');retry.current.attempt=0;}
    catch(reason){
      if(reason instanceof ApiError&&reason.status===401){setSession(null);setMe(null);setCsrf(undefined);setError('');}
      else{setError(errorText(reason));const delay=Math.min(30000,1000*2**Math.min(retry.current.attempt++,5));retry.current.timer=window.setTimeout(()=>void refresh(),delay);}
    }finally{setLoading(false);}
  },[]);
  useEffect(()=>()=>clearTimeout(retry.current.timer),[]);
  // A session that ended (sign-out elsewhere, expiry, revocation) clears the tab and asks to sign in again.
  const go=useRef(navigate);go.current=navigate;
  useEffect(()=>{setSessionHandlers({
    unauthorized:()=>{setSession(null);setMe(null);setCsrf(undefined);setError('Your session ended. Sign in again to continue.');if(!here.current.startsWith('/sign-in'))go.current(`/sign-in?next=${encodeURIComponent(here.current)}`,{replace:true});},
    identityChanged:()=>void refresh(),
  });},[refresh]);
  useEffect(()=>{if(native)setLoading(false);else void refresh();},[refresh]);
  const logout=async()=>{await disconnect();setSession(null);setMe(null);setCsrf(undefined);};
  if(loading)return <main className="welcome" role="status">Connecting to your workspace…</main>;
  const signIn=<SignIn error={error} connected={refresh}/>;
  return <Routes>
    <Route path="/sign-in" element={me?<Navigate to={nextPath(location.search)} replace/>:signIn}/>
    <Route path="/sign-in/verify" element={<MagicLink me={me} connected={refresh}/>}/>
    <Route path="/device" element={me?(native?<main className="welcome"><h1>Approve in your browser</h1><p>Open the device verification URL in a browser signed in to this workspace. API keys cannot approve new credentials.</p></main>:<Device me={me}/>):signIn}/>
    <Route path="*" element={me?<WorkspaceProvider key={`${me.user.id}:${me.user.role}:${me.credential.scope}`} me={me} refreshAuthority={refresh}><SignedIn logout={logout}/></WorkspaceProvider>:signIn}/>
  </Routes>;
}
function SignedIn({logout}:{logout:()=>Promise<void>}) {
  const {admin}=useWorkspace();
  return <Routes>
    <Route path="/bots" element={<Shell logout={logout}><BotPicker/></Shell>}/>
    <Route path="/bots/:botId/*" element={<BotRoute logout={logout}/>}/>
    <Route path="/tasks/:boardId?" element={<Shell logout={logout}><BoardsPage/></Shell>}/>
    <Route path="/chat/:channelId?" element={<Shell logout={logout}><ChatPage/></Shell>}/>
    <Route path="/secrets" element={<Shell logout={logout}><SecretsPage/></Shell>}/>
    <Route path="/skills" element={<Shell logout={logout}><SkillsPage/></Shell>}/>
    <Route path="/account" element={<Shell logout={logout}><AccountPage/></Shell>}/>
    {admin&&<Route path="/admin/:section?" element={<Shell logout={logout}><AdminPage/></Shell>}/>}
    <Route path="*" element={<Navigate to="/bots" replace/>}/>
  </Routes>;
}
/** A sign-in failure in words: admission refusals, wrong or expired codes and the attempt limit. */
function signInError(reason:unknown,email:string) {
  if(reason instanceof ApiError){
    if(reason.detail.code==='not_admitted')return reason.message.includes('disabled')?reason.message:`${email||'This email'} is not a member of this workspace. Ask an admin for an invitation, then sign in again.`;
    if(reason.status===429)return 'Too many attempts. Request a new code and try again.';
    if(reason.status===400&&reason.message.includes('link'))return 'This sign-in link is invalid or has expired. Request a new one.';
    if(reason.status===400&&reason.message.includes('code'))return 'That code is wrong or has expired. Check it, or request a new code.';
  }
  return errorText(reason);
}
const verifiedSchema=z.object({csrf_token:z.string()});
function SignIn({error,connected}:{error:string;connected:()=>Promise<void>}) {
  const action=useAction();const [baseUrl,setBaseUrl]=useState('https://');const [key,setKey]=useState('');
  const [email,setEmail]=useState('');const [code,setCode]=useState('');const [step,setStep]=useState<'email'|'code'|'link'>('email');
  const send=(kind:'code'|'link')=>void action.run(async()=>{try{await api(`${API}/auth/${kind==='code'?'code':'magic-link'}`,'POST',{email:email.trim()});setCode('');setStep(kind);}catch(reason){throw new Error(signInError(reason,email.trim()));}});
  const [switching,setSwitching]=useState<{current:string;email:string}>();
  const verify=(replace=false)=>void action.run(async()=>{try{const verified=await api(`${API}/auth/code/verify`,'POST',{email:email.trim(),code:code.trim().toLowerCase(),...(replace?{replace_session:true}:{})},undefined,verifiedSchema);setCsrf(verified.csrf_token);}catch(reason){const exists=sessionExists(reason);if(exists){setSwitching(exists);return;}throw new Error(signInError(reason,email.trim()));}setSwitching(undefined);await connected();});
  const intro=<><div className="brand">S<span>starkbot</span></div><h1>Your team, in sync.</h1><p className="muted">Shared conversations, remote coding agents, and living task boards.</p></>;
  if(native)return <main className="welcome">{intro}<ErrorNotice message={error||action.error}/><form onSubmit={event=>{event.preventDefault();void action.run(async()=>{await nativeConnect(baseUrl,key);setKey('');await connected();});}}><label>Server origin<input type="url" required value={baseUrl} onChange={e=>setBaseUrl(e.target.value)} placeholder="https://your-workspace.example"/></label><label>API key<input type="password" required autoComplete="off" value={key} onChange={e=>setKey(e.target.value)}/></label><button className="primary" disabled={action.busy}>Connect securely</button><p className="muted">Create a key under Account in the browser, or sign in with the starkbot CLI. The key stays in this app's memory until you disconnect or quit; it is never written to disk.</p></form></main>;
  return <main className="welcome">{intro}<ErrorNotice message={error||action.error}/>
    {step==='email'?<form onSubmit={event=>{event.preventDefault();send('code');}}>
      <label>Email<input type="email" required autoComplete="email" autoFocus value={email} onChange={e=>setEmail(e.target.value)} placeholder="you@example.com"/></label>
      <button className="primary" disabled={action.busy||!email.trim()}>Email me a sign-in code</button>
      <button type="button" disabled={action.busy||!email.trim()} onClick={()=>send('link')}>Email me a sign-in link instead</button>
      <p className="muted">Invited? Sign in with the email address your invitation was sent to.</p>
    </form>:step==='code'&&switching?<div className="welcome-step">
      <p role="status">This browser is signed in as <strong>{switching.current}</strong>. Switch to <strong>{switching.email}</strong>?</p>
      <button className="primary" disabled={action.busy} onClick={()=>verify(true)}>Switch to {switching.email}</button>
      <button disabled={action.busy} onClick={()=>{setSwitching(undefined);void connected();}}>Stay signed in as {switching.current}</button>
    </div>:step==='code'?<form onSubmit={event=>{event.preventDefault();verify();}}>
      <p role="status">We sent a 6-character code to <strong>{email.trim()}</strong>.</p>
      <label>Sign-in code<input required autoFocus inputMode="text" autoComplete="one-time-code" autoCapitalize="none" spellCheck={false} minLength={6} maxLength={6} pattern="[A-Za-z0-9]{6}" value={code} onChange={e=>setCode(e.target.value.replace(/\s/g,''))}/></label>
      <button className="primary" disabled={action.busy||code.trim().length!==6}>Verify and sign in</button>
      <button type="button" disabled={action.busy} onClick={()=>send('code')}>Send a new code</button>
      <button type="button" disabled={action.busy} onClick={()=>{setStep('email');setCode('');action.setError('');}}>Use a different email</button>
    </form>:<div className="welcome-step">
      <p role="status">We sent a sign-in link to <strong>{email.trim()}</strong>. Open it in this browser to continue.</p>
      <button disabled={action.busy} onClick={()=>send('link')}>Send a new link</button>
      <button disabled={action.busy} onClick={()=>{setStep('email');action.setError('');}}>Use a different email</button>
    </div>}
  </main>;
}
/** `?next=` of the sign-in URL: a path on this origin, else the bot list. */
function nextPath(search:string){const next=new URLSearchParams(search).get('next');return next&&next.startsWith('/')&&!next.startsWith('//')&&!next.startsWith('/sign-in')?next:'/bots';}
/** A 409 `session_exists`: this browser is signed in as someone else; switching needs `replace_session`. */
function sessionExists(reason:unknown){
  if(!(reason instanceof ApiError&&reason.status===409&&reason.detail.code==='session_exists'))return undefined;
  const detail=z.object({current_email:z.string().nullish(),email:z.string().nullish()}).safeParse(reason.detail);
  return {current:detail.success&&detail.data.current_email||'another account',email:detail.success&&detail.data.email||'this account'};
}
const previewSchema=z.object({email:z.string()});
/** Landing page of an emailed sign-in link (`/sign-in/verify?token=…`). Nothing happens on load:
 * the person confirms the account first, and switching away from a signed-in account is a second, explicit choice. */
function MagicLink({me,connected}:{me:Me|null;connected:()=>Promise<void>}) {
  const location=useLocation();const navigate=useNavigate();const action=useAction();
  const token=new URLSearchParams(location.search).get('token');
  const [email,setEmail]=useState<string|null>();const [switching,setSwitching]=useState<{current:string;email:string}>();const [used,setUsed]=useState(false);
  useEffect(()=>{
    if(!token)return;let live=true;
    api(`${API}/auth/magic-link/preview`,'POST',{token},undefined,previewSchema)
      .then(value=>{if(live)setEmail(value.email);})
      .catch(reason=>{if(!live)return;if(reason instanceof ApiError&&reason.status===400)setUsed(true);setEmail(null);});
    return()=>{live=false;};
  },[token]);
  const verify=(replace:boolean)=>void action.run(async()=>{
    try{const verified=await api(`${API}/auth/magic-link/verify`,'POST',{token,...(replace?{replace_session:true}:{})},undefined,verifiedSchema);setCsrf(verified.csrf_token);}
    catch(reason){
      const exists=sessionExists(reason);if(exists){setSwitching(exists);return;}
      if(reason instanceof ApiError&&reason.status===400){setUsed(true);return;}
      throw new Error(signInError(reason,''));
    }
    await connected();navigate('/bots',{replace:true});
  });
  const brand=<div className="brand">S<span>starkbot</span></div>;
  if(!token)return <main className="welcome">{brand}<h1>Sign-in failed</h1><ErrorNotice message="This sign-in link is incomplete. Request a new one."/><Link className="button primary" to="/sign-in">Back to sign in</Link></main>;
  const signedInAs=me?.user.email;
  // A used or expired link while already signed in (or a link for the account already signed in) needs nothing.
  if(me&&(used||(email&&email.toLowerCase()===signedInAs?.toLowerCase())))return <main className="welcome">{brand}<h1>You're already signed in</h1><p>You are signed in as <strong>{signedInAs}</strong>.{used?' This sign-in link was already used or has expired.':''}</p><Link className="button primary" to="/bots">Continue to your workspace</Link></main>;
  if(used)return <main className="welcome">{brand}<h1>Sign-in failed</h1><ErrorNotice message="This sign-in link is invalid or has expired. Request a new one."/><Link className="button primary" to="/sign-in">Back to sign in</Link></main>;
  if(switching)return <main className="welcome">{brand}<h1>Switch accounts?</h1><ErrorNotice message={action.error}/><p role="status">You are signed in as <strong>{switching.current}</strong>. Switch to <strong>{switching.email}</strong>?</p><p className="muted">Only switch if you requested this sign-in link yourself. Other tabs of this workspace will reload as the new account.</p><button className="primary" disabled={action.busy} onClick={()=>verify(true)}>Switch to {switching.email}</button><Link className="button" to="/bots">Stay signed in as {switching.current}</Link></main>;
  if(email===undefined)return <main className="welcome">{brand}<p role="status">Checking your sign-in link…</p></main>;
  return <main className="welcome">{brand}<h1>{email?<>Sign in as {email}?</>:'Continue signing in?'}</h1><ErrorNotice message={action.error}/>
    <p className="muted">Only continue if you requested this sign-in link yourself.</p>
    <button className="primary" autoFocus disabled={action.busy} onClick={()=>verify(false)}>{email?`Sign in as ${email}`:'Sign in'}</button>
    <Link className="button" to={me?'/bots':'/sign-in'}>Cancel</Link></main>;
}
/** Approves a CLI's device login. The code is always typed: a prefilled link could come from someone else's terminal. */
function Device({me}:{me:Me}) {
  const [code,setCode]=useState('');const [scope,setScope]=useState(me.user.role==='viewer'?'read':'control');const [approved,setApproved]=useState(false);const action=useAction();
  const scopes=me.user.role==='admin'?['read','control','admin']:me.user.role==='member'?['read','control']:['read'];
  return <main className="welcome"><h1>Approve a device</h1><div className="notice" role="note"><strong>Only approve a code you just saw in your own terminal.</strong> Approving someone else's code gives them an API key that acts as you.</div><p>This issues an API key that acts as you ({me.user.email}), never with more authority than your role.</p><ErrorNotice message={action.error}/>{approved?<><p role="status">Device approved. Return to your device.</p><Link to="/bots">Back to your workspace</Link></>:<form onSubmit={e=>{e.preventDefault();void action.run(async()=>{await api(`${API}/device/approve`,'POST',{user_code:code.trim(),scope,name:'Approved device'});setApproved(true);});}}><label>Code shown in your terminal<input required autoFocus autoComplete="off" spellCheck={false} value={code} onChange={e=>setCode(e.target.value)}/></label><label>Scope<select value={scope} onChange={e=>setScope(e.target.value)}>{scopes.map(item=><option key={item} value={item}>{item[0].toUpperCase()+item.slice(1)}</option>)}</select></label><button className="primary" disabled={action.busy||!code.trim()}>Approve device</button></form>}</main>;
}
function BotRoute({logout}:{logout:()=>Promise<void>}) {
  const {botId}=useParams();const bot=useResource(botId?`${API}/bots/${encodeURIComponent(botId)}`:null,botSchema);
  if(bot.error)return <Shell logout={logout}><BotUnavailable error={bot.error}/></Shell>;
  if(!bot.data)return <Shell logout={logout}><Loading loading/></Shell>;
  const valid=bot.data;const root=`/bots/${valid.id}`;
  return <BotProvider key={valid.id} bot={valid}><Shell bot={valid} logout={logout}><Routes>
    <Route index element={<BotOverview/>}/>
    <Route path="agent/:sessionId/settings" element={<AgentPage/>}/>
    <Route path="agent/:sessionId?" element={<AgentPage/>}/>
    <Route path="connections" element={<BotConnections/>}/>
    <Route path="keys" element={<BotApiKeys/>}/>
    <Route path="skills" element={<BotSkillsPage/>}/>
    <Route path="evals" element={<EvalsPage/>}/>
    <Route path="evals/:evalId" element={<EvalsPage/>}/>
    <Route path="settings" element={<BotSettings key={valid.id} refresh={bot.refresh}/>}/>
    <Route path="*" element={<main className="workspace page"><h1>Page not found</h1><Link to={`${root}/agent`}>Open Agent Chat</Link></main>}/>
  </Routes></Shell></BotProvider>;
}
function preference(key:string,fallback:string){try{return localStorage.getItem(key)||fallback;}catch{return fallback;}}
const botAreas=[['agent','Agent Chat','agent'],['skills','Skills','skills'],['evals','Evals','evals'],['connections','Connections','connections'],['keys','API keys','keys'],['settings','Settings','settings']] as const;
function Shell({bot,logout,children}:{bot?:Bot;logout:()=>Promise<void>;children:ReactNode}) {
  const {me,admin}=useWorkspace();
  const action=useAction();const [collapsed,setCollapsed]=useState(()=>preference('starkbot-sidebar-collapsed',window.matchMedia('(max-width:700px)').matches?'true':'false')==='true');const [theme,setTheme]=useState(()=>preference('starkbot-theme','dark'));
  const mobile=useMobileNavigation();const [navigationOpen,setNavigationOpen]=useState(false);const location=useLocation();
  const navigation=useDialogFocus(mobile&&navigationOpen,()=>setNavigationOpen(false),'mobile-navigation-toggle');
  useEffect(()=>{setNavigationOpen(false);},[location.pathname,location.search,mobile]);
  useEffect(()=>{try{localStorage.setItem('starkbot-sidebar-collapsed',String(collapsed));}catch{}},[collapsed]);
  useEffect(()=>{document.documentElement.dataset.theme=theme;try{localStorage.setItem('starkbot-theme',theme);}catch{}},[theme]);
  const home=bot?`/bots/${bot.id}`:'/bots';const title=bot?.name||'starkbot';
  const pill=({isActive}:{isActive:boolean})=>`primary-pill${isActive?' active':''}`;
  return <div className={`app-shell${collapsed?' primary-collapsed':''}${navigationOpen?' mobile-navigation-open':''}`}>
    <header className="mobile-shell-header" inert={mobile&&navigationOpen}>
      <button id="mobile-navigation-toggle" aria-label="Open navigation" aria-controls="primary-navigation" aria-expanded={navigationOpen} aria-haspopup="dialog" onClick={()=>setNavigationOpen(true)}><NavIcon name="menu"/><span>Menu</span></button>
      <Link className="mobile-context-link" to={home} aria-label={title}><span className="mobile-context-caption">{bot?'Bot':'Workspace'}</span><strong>{title}</strong></Link>
    </header>
    <aside id="primary-navigation" ref={navigation} className="primary-sidebar" aria-label="Main navigation" role={mobile&&navigationOpen?'dialog':undefined} aria-modal={mobile&&navigationOpen?true:undefined} tabIndex={-1} onClick={event=>{if(mobile&&event.target instanceof Element&&event.target.closest('a[href]'))setNavigationOpen(false);}}>
    <Link className="brand" to="/bots" aria-label="starkbot bots">S<span>starkbot</span></Link>
    <button className="mobile-nav-close" onClick={()=>setNavigationOpen(false)}>Close navigation <span aria-hidden="true">×</span></button>
    <button className="sidebar-collapse" aria-label={collapsed?'Expand navigation':'Collapse navigation'} aria-expanded={!collapsed} aria-controls="primary-links" onClick={()=>setCollapsed(value=>!value)}><span aria-hidden="true">{collapsed?'»':'«'}</span><span className="primary-label">Collapse</span></button>
    <nav id="primary-links">
      <NavLink end className={pill} to="/bots" title="Bots" aria-label="Bots"><NavIcon name="bots"/><span className="primary-label">Bots</span></NavLink>
      {bot&&<div className="primary-group" role="group" aria-label={`Bot ${bot.name}`}>
        <NavLink end className={({isActive})=>`primary-pill bot-pill${isActive?' active':''}`} to={home} title={bot.name} aria-label={`${bot.name} overview`}><span className="primary-icon" aria-hidden="true"><span className="bot-pill-swatch" style={{'--swatch':bot.color} as CSSProperties}/></span><span className="primary-label">{bot.name}</span></NavLink>
        {botAreas.map(([area,label,icon])=><NavLink key={area} className={({isActive})=>`primary-pill primary-sub${isActive?' active':''}`} to={`${home}/${area}`} title={label} aria-label={label}><NavIcon name={icon}/><span className="primary-label">{label}</span></NavLink>)}
      </div>}
      <NavLink className={pill} to="/tasks" title="Tasks" aria-label="Tasks"><NavIcon name="tasks"/><span className="primary-label">Tasks</span></NavLink>
      <NavLink className={pill} to="/chat" title="Chat" aria-label="Chat"><NavIcon name="chat"/><span className="primary-label">Chat</span></NavLink>
      <NavLink className={pill} to="/skills" title="Skill library" aria-label="Skill library"><NavIcon name="skills"/><span className="primary-label">Skill library</span></NavLink>
      <NavLink className={pill} to="/secrets" title="Secrets Store" aria-label="Secrets Store"><NavIcon name="secrets"/><span className="primary-label">Secrets</span></NavLink>
      {admin&&<NavLink className={pill} to="/admin" title="Admin" aria-label="Admin"><NavIcon name="settings"/><span className="primary-label">Admin</span></NavLink>}
    </nav><div className="primary-bottom">
      <NavLink className={pill} to="/account" title={`Account: ${me.user.display_name} (${me.user.email}, ${me.user.role})`} aria-label="Account"><NavIcon name="account"/><span className="primary-label">{me.user.display_name}</span></NavLink>
      <WorkspaceConnection/>
      <button className="primary-pill" aria-label={`Switch to ${theme==='dark'?'light':'dark'} theme`} title="Switch theme" onClick={()=>setTheme(theme==='dark'?'light':'dark')}><NavIcon name="theme"/><span className="primary-label">{theme==='dark'?'Light':'Dark'}</span></button>
      <button className="primary-pill" aria-label="Sign out" title="Sign out" disabled={action.busy} onClick={()=>void action.run(logout)}><NavIcon name="logout"/><span className="primary-label">Sign out</span></button><ErrorNotice message={action.error}/>
    </div></aside><div className="shell-content" inert={mobile&&navigationOpen}>{children}</div></div>;
}
const iconPaths={
  menu:'M3 6h18 M3 12h18 M3 18h18',
  bots:'M5 8h14v11H5Z M12 4v4 M9 13h.01 M15 13h.01 M9 16h6',
  agent:'M4 4h16v12H9l-5 4Z M8 8h8 M8 12h5',
  tasks:'m3 6 2 2 3-4 M11 6h10 m-18 7 2 2 3-4 M11 13h10 M4 20h17',
  chat:'M3 3h16v12H8l-5 4Z M9 19h7l5 3V8',
  skills:'M5 4h11a3 3 0 0 1 3 3v13H8a3 3 0 0 1-3-3Z M5 17a3 3 0 0 1 3-3h11 M9 8h6',
  evals:'M9 3h6 M10 3v6l-5 9a2 2 0 0 0 1.7 3h10.6a2 2 0 0 0 1.7-3l-5-9V3 M7.5 14h9',
  connections:'M9 7H6a5 5 0 0 0 0 10h3 M15 7h3a5 5 0 0 1 0 10h-3 M8 12h8',
  keys:'M14 10a4 4 0 1 0-4 4l-6 6v2h3v-2h2v-2h2l1-1a4 4 0 0 0 2-7',
  secrets:'M6 11h12v10H6Z M8 11V8a4 4 0 0 1 8 0v3',
  settings:'M12 8a4 4 0 1 0 0 8 4 4 0 0 0 0-8 M12 2v3 m0 14v3 M2 12h3 m14 0h3 M5 5l2 2 m10 10 2 2 M5 19l2-2 M17 7l2-2',
  account:'M12 12a4 4 0 1 0 0-8 4 4 0 0 0 0 8 M4 21a8 8 0 0 1 16 0',
  theme:'M12 3a9 9 0 1 0 0 18V3Z M12 3a9 9 0 0 1 0 18',
  logout:'M10 4H4v16h6 M9 12h12 m-5-5 5 5-5 5',
} as const;
function NavIcon({name}:{name:keyof typeof iconPaths}) {
  return <span className="primary-icon" aria-hidden="true"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round" focusable="false"><path d={iconPaths[name]}/></svg></span>;
}
