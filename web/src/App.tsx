import { useCallback, useEffect, useState, type ReactNode } from 'react';
import { BrowserRouter, Link, Navigate, NavLink, Route, Routes, useLocation, useParams } from 'react-router-dom';
import { z } from 'zod';
import { ApiError, api, disconnect, errorText, native, nativeConnect, setCsrf } from './transport';
import { meSchema, projectSchema, botSchema, type Me } from './models';
import { ErrorNotice, Loading, ProjectConnection, ProjectProvider, useAction, useDialogFocus, useMobileNavigation, useResource } from './state';
import { ChatPage } from './Chat';
import { AgentPage } from './Agent';
import { BoardsPage } from './Boards';
import { AdminDashboard, BotApiKeys, SettingsPage } from './Settings';
import { ProjectWorkspace } from './Projects';
import { BotOverview, BotPicker, BotSettings, BotUnavailable } from './Bots';
import { SecretsPage } from './Secrets';
import { SkillsPage } from './Skills';
import { BotSkillsPage } from './BotSkills';
import { EvalsPage } from './Evals';
export function App() { return <BrowserRouter><IdentityApp/></BrowserRouter>; }
function IdentityApp() {
  const [me,setMe]=useState<Me|null>(null);const [loading,setLoading]=useState(true);const [error,setError]=useState('');
  const location=useLocation();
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
  const refresh=useCallback(async()=>{try{const identity=await api('/api/v2/me','GET',undefined,undefined,meSchema);setCsrf(identity.csrf_token||undefined);setMe(identity);setError('');}catch(reason){setMe(null);setCsrf(undefined);setError(reason instanceof ApiError&&reason.status===401?'':errorText(reason));}finally{setLoading(false);}},[]);
  useEffect(()=>{if(native)setLoading(false);else void refresh();},[refresh]);
  const logout=async()=>{await disconnect();setMe(null);setCsrf(undefined);};
  if(loading)return <main className="welcome" role="status">Connecting to your workspace…</main>;
  const login=<Login error={error} connected={refresh} returnPath={location.pathname+location.search+location.hash}/>;
  return <Routes>
    <Route path="/login" element={me?<Navigate to="/bots" replace/>:<Login error={error} connected={refresh}/>}/>
    <Route path="/invites/:token" element={<Invite me={me} refresh={refresh}/>}/>
    <Route path="/device" element={me?(native?<main className="welcome"><h1>Approve in your browser</h1><p>Open the device verification URL in a browser signed in to Google. API keys cannot approve new credentials.</p></main>:<Device me={me}/>):login}/>
    <Route path="/bots" element={me?<Shell me={me} logout={logout}><BotPicker me={me} refresh={refresh}/></Shell>:login}/>
    <Route path="/bots/:botId/*" element={me?<BotRoute key={me.user.id} me={me} logout={logout} refresh={refresh}/>:login}/>
    <Route path="/secrets" element={me?<Shell me={me} logout={logout}><SecretsPage/></Shell>:login}/>
    <Route path="/skills" element={me?<Shell me={me} logout={logout}><SkillsPage/></Shell>:login}/>
    <Route path="/projects" element={<Navigate to="/bots" replace/>}/>
    <Route path="/projects/:projectId/*" element={me?<ProjectRoute key={me.user.id} me={me} logout={logout} refresh={refresh}/>:login}/>
    <Route path="*" element={<Navigate to={me?'/bots':'/login'} replace/>}/>
  </Routes>;
}
function Login({error,connected,returnPath='/bots'}:{error:string;connected:()=>Promise<void>;returnPath?:string}) {
  const action=useAction();const [baseUrl,setBaseUrl]=useState('https://');const [key,setKey]=useState('');
  return <main className="welcome"><div className="brand">S<span>starkbot</span></div><h1>Your team, in sync.</h1><p className="muted">Shared conversations, remote coding agents, and living task boards.</p><ErrorNotice message={error||action.error}/>{native?<form onSubmit={event=>{event.preventDefault();void action.run(async()=>{await nativeConnect(baseUrl,key);setKey('');await connected();});}}><label>Server origin<input type="url" required value={baseUrl} onChange={e=>setBaseUrl(e.target.value)} placeholder="https://your-workspace.example"/></label><label>Project API key<input type="password" required autoComplete="off" value={key} onChange={e=>setKey(e.target.value)}/></label><button className="primary" disabled={action.busy}>Connect securely</button><p className="muted">Create a scoped key in browser project settings. Credentials stay in the operating system keychain.</p></form>:<a className="button primary" href={`/auth/google/start?return_to=${encodeURIComponent(returnPath)}`}>Continue with Google</a>}</main>;
}
const inviteSchema=z.object({project_name:z.string(),email:z.string(),role:z.string(),expires_at:z.string()});
function Invite({me,refresh}:{me:Me|null;refresh:()=>Promise<void>}) {
  const {token}=useParams();const [invite,setInvite]=useState<z.infer<typeof inviteSchema>>();const action=useAction();const [accepted,setAccepted]=useState<string>();
  useEffect(()=>{let active=true;setInvite(undefined);action.setError('');void api(`/auth/invites/${encodeURIComponent(token||'')}`,'GET',undefined,undefined,inviteSchema).then(value=>{if(active)setInvite(value);}).catch(reason=>{if(active)action.setError(errorText(reason));});return()=>{active=false;};},[token]);
  if(accepted)return <Navigate to={`/projects/${accepted}/chat`} replace/>;
  return <main className="welcome"><h1>You're invited</h1><ErrorNotice message={action.error}/>{invite&&<><p>Join <strong>{invite.project_name}</strong> as {invite.role}.</p><p>For {invite.email} · expires {new Date(invite.expires_at).toLocaleString()}</p>{native?<p className="notice">Open this invitation in a browser signed in with Google. Project keys cannot accept invitations.</p>:me?<><p>Signed in as {me.user.email}</p><button className="primary" disabled={action.busy} onClick={()=>void action.run(async()=>{const value=await api('/api/v2/invitations/accept','POST',{token},undefined,z.object({project_id:z.string()}));await refresh();setAccepted(value.project_id);})}>Accept invitation</button></>:<a className="button primary" href={`/auth/google/start?return_to=${encodeURIComponent(`/invites/${token}`)}`}>Sign in to accept</a>}</>}</main>;
}
function Device({me}:{me:Me}) {
  const [code,setCode]=useState(new URLSearchParams(location.search).get('user_code')||'');const [projectId,setProjectId]=useState(me.projects[0]?.id||'');const [scope,setScope]=useState('control');const [approved,setApproved]=useState(false);const action=useAction();
  return <main className="welcome"><h1>Approve a device</h1><p>Only approve a code shown by a device you are signing in to. This issues a project-scoped credential.</p><ErrorNotice message={action.error}/>{approved?<p role="status">Device approved. Return to your device.</p>:<form onSubmit={e=>{e.preventDefault();void action.run(async()=>{await api('/api/v2/device/approve','POST',{user_code:code,project_id:projectId,scope,name:'Approved device'});setApproved(true);});}}><label>Device code<input required value={code} onChange={e=>setCode(e.target.value)}/></label><label>Project<select required value={projectId} onChange={e=>setProjectId(e.target.value)}>{me.projects.map(project=><option key={project.id} value={project.id}>{project.name}</option>)}</select></label><label>Scope<select value={scope} onChange={e=>setScope(e.target.value)}><option value="read">Read</option><option value="control">Control</option></select></label><button className="primary" disabled={action.busy||!projectId}>Approve device</button></form>}</main>;
}
function ProjectRoute({me,logout,refresh}:{me:Me;logout:()=>Promise<void>;refresh:()=>Promise<void>}) {
  const {projectId}=useParams();const location=useLocation();const project=useResource(projectId?`/api/v2/projects/${encodeURIComponent(projectId)}`:null,projectSchema);
  const valid=project.data?.id===projectId?project.data:undefined;
  if(project.error)return <Shell me={me} logout={logout}><main className="workspace project-picker"><h1>Project unavailable</h1><ErrorNotice message={project.error}/><p>This project may have been deleted or your access changed.</p><button onClick={()=>void project.refresh().catch(()=>{})}>Try again</button><Link className="button" to="/bots">Choose a bot</Link></main></Shell>;
  if(!valid)return <Shell me={me} logout={logout}><Loading loading/></Shell>;
  return <ProjectProvider key={`${me.user.id}:${valid.id}:${valid.role}`} me={me} projectId={valid.id} role={valid.role} refreshAuthority={async()=>{await Promise.all([refresh(),project.refresh()]);}}><ProjectWorkspace project={valid}><Shell me={me} project={valid} logout={logout}><Routes>
    <Route path="agent/:sessionId/settings" element={<AgentPage/>}/>
    <Route path="agent/:sessionId?" element={<AgentPage/>}/>
    <Route path="tasks/:boardId?" element={<BoardsPage/>}/>
    <Route path="chat/:channelId?" element={<ChatPage/>}/>
    <Route path="admin" element={<AdminDashboard/>}/>
    <Route path="settings/:section?" element={<SettingsPage/>}/>
    <Route path="*" element={<main className="workspace project-picker"><h1>Page not found</h1><Link to={`/projects/${valid.id}/agent`}>Open Agent Chat</Link></main>}/>
  </Routes></Shell></ProjectWorkspace></ProjectProvider>;
}
function BotRoute({me,logout,refresh}:{me:Me;logout:()=>Promise<void>;refresh:()=>Promise<void>}) {
  const {botId}=useParams();const bot=useResource(botId?`/api/v2/bots/${encodeURIComponent(botId)}`:null,botSchema);
  if(bot.error)return <Shell me={me} logout={logout}><BotUnavailable error={bot.error}/></Shell>;
  if(!bot.data)return <Shell me={me} logout={logout}><Loading loading/></Shell>;
  const valid=bot.data;
  const root=`/bots/${valid.id}`;
  return <ProjectProvider key={`${me.user.id}:${valid.id}:${valid.role}`} me={me} projectId={valid.agent_project.id} role={valid.role} root={root} refreshAuthority={async()=>{await Promise.all([refresh(),bot.refresh()]);}}><ProjectWorkspace project={valid.agent_project}><Shell me={me} project={valid.agent_project} bot={valid} rootPath={root} logout={logout}><Routes>
    <Route index element={<BotOverview bot={valid}/>}/>
    <Route path="agent/:sessionId/settings" element={<AgentPage/>}/>
    <Route path="agent/:sessionId?" element={<AgentPage/>}/>
    <Route path="connections" element={<AdminDashboard/>}/>
    <Route path="keys" element={<BotApiKeys/>}/>
    <Route path="skills" element={<BotSkillsPage bot={valid} me={me}/>}/>
    <Route path="evals" element={<EvalsPage/>}/>
    <Route path="evals/:evalId" element={<EvalsPage/>}/>
    <Route path="settings" element={<BotSettings key={valid.id} bot={valid} refresh={async()=>{await Promise.all([refresh(),bot.refresh()]);}}/>}/>
    <Route path="*" element={<main className="workspace project-picker"><h1>Page not found</h1><Link to={`${root}/agent`}>Open Agent Chat</Link></main>}/>
  </Routes></Shell></ProjectWorkspace></ProjectProvider>;
}
function preference(key:string,fallback:string){try{return localStorage.getItem(key)||fallback;}catch{return fallback;}}
function Shell({me,project,bot,rootPath,logout,children}:{me:Me;project?:z.infer<typeof projectSchema>;bot?:z.infer<typeof botSchema>;rootPath?:string;logout:()=>Promise<void>;children:ReactNode}) {
  const action=useAction();const [collapsed,setCollapsed]=useState(()=>preference('starkbot-sidebar-collapsed',window.matchMedia('(max-width:700px)').matches?'true':'false')==='true');const [theme,setTheme]=useState(()=>preference('starkbot-theme','dark'));
  const mobile=useMobileNavigation();const [navigationOpen,setNavigationOpen]=useState(false);const location=useLocation();
  const navigation=useDialogFocus(mobile&&navigationOpen,()=>setNavigationOpen(false),'mobile-navigation-toggle');
  useEffect(()=>{setNavigationOpen(false);},[location.pathname,location.search,mobile]);
  useEffect(()=>{try{localStorage.setItem('starkbot-sidebar-collapsed',String(collapsed));}catch{}},[collapsed]);
  useEffect(()=>{document.documentElement.dataset.theme=theme;try{localStorage.setItem('starkbot-theme',theme);}catch{}},[theme]);
  const root=project?(rootPath||`/projects/${project.id}`):null;const home=bot?`/bots/${bot.id}`:'/bots';const title=bot?.name||project?.name||'Your bots';
  const areas=bot?([['','Overview','project'],['agent','Agent Chat','agent'],['skills','Skills','skills'],['evals','Evals','evals'],['connections','Connections','settings'],['keys','API keys','settings'],['settings','Settings','settings']] as const):([['agent','Agent Chat','agent'],['tasks','Tasks','tasks'],['chat','Chat','chat']] as const);
  return <div className={`app-shell${collapsed?' primary-collapsed':''}${navigationOpen?' mobile-navigation-open':''}`}>
    <header className="mobile-shell-header" inert={mobile&&navigationOpen}>
      <button id="mobile-navigation-toggle" aria-label="Open navigation" aria-controls="primary-navigation" aria-expanded={navigationOpen} aria-haspopup="dialog" onClick={()=>setNavigationOpen(true)}><NavIcon name="menu"/><span>Menu</span></button>
      <Link className="mobile-project-link" to={home} aria-label={title}><span className="mobile-project-caption">{bot?'Bot':'Workspace'}</span><strong>{title}</strong></Link>
    </header>
    <aside id="primary-navigation" ref={navigation} className="primary-sidebar" aria-label="Main navigation" role={mobile&&navigationOpen?'dialog':undefined} aria-modal={mobile&&navigationOpen?true:undefined} tabIndex={-1} onClick={event=>{if(mobile&&event.target instanceof Element&&event.target.closest('a[href]'))setNavigationOpen(false);}}>
    <Link className="brand" to={home} aria-label="starkbot bots">S<span>starkbot</span></Link>
    <button className="mobile-nav-close" onClick={()=>setNavigationOpen(false)}>Close navigation <span aria-hidden="true">×</span></button>
    <button className="sidebar-collapse" aria-label={collapsed?'Expand navigation':'Collapse navigation'} aria-expanded={!collapsed} aria-controls="primary-links" onClick={()=>setCollapsed(value=>!value)}><span aria-hidden="true">{collapsed?'»':'«'}</span><span className="primary-label">Collapse</span></button>
    <nav id="primary-links"><Link className="primary-pill project-pill" to={home} title={title} aria-label={title}><NavIcon name="project"/><span className="primary-label">{title}</span></Link>
      {areas.map(([area,label,icon])=>root?<NavLink key={area} end={!area} className={({isActive})=>`primary-pill${isActive?' active':''}`} to={area?`${root}/${area}`:root} title={label} aria-label={label}><NavIcon name={icon}/><span className="primary-label">{label}</span></NavLink>:null)}
      {root&&!bot&&project?.role==='admin'&&<NavLink className="primary-pill" to={`${root}/admin`} title="Admin dashboard" aria-label="Admin dashboard"><NavIcon name="settings"/><span className="primary-label">Admin dashboard</span></NavLink>}
    </nav><div className="primary-bottom">{root&&!bot&&<NavLink className="primary-pill" to={`${root}/settings`} title="Project settings" aria-label="Project settings"><NavIcon name="settings"/><span className="primary-label">Settings</span></NavLink>}
      <Link className="primary-pill" to="/secrets" title="Secrets Store" aria-label="Secrets Store"><NavIcon name="settings"/><span className="primary-label">Secrets</span></Link>
      <Link className="primary-pill" to="/skills" title="Skill library" aria-label="Skill library"><NavIcon name="skills"/><span className="primary-label">Skill library</span></Link>
      <span className="primary-account" title={`${me.user.display_name} (${me.user.email})`}>{me.user.display_name}</span>
      {project&&<ProjectConnection/>}
      <button className="primary-pill" aria-label={`Switch to ${theme==='dark'?'light':'dark'} theme`} title="Switch theme" onClick={()=>setTheme(theme==='dark'?'light':'dark')}><NavIcon name="theme"/><span className="primary-label">{theme==='dark'?'Light':'Dark'}</span></button>
      <button className="primary-pill" aria-label="Sign out" title="Sign out" disabled={action.busy} onClick={()=>void action.run(logout)}><NavIcon name="logout"/><span className="primary-label">Sign out</span></button><ErrorNotice message={action.error}/>
    </div></aside><div className="shell-content" inert={mobile&&navigationOpen}>{children}</div></div>;
}
const iconPaths={
  menu:'M3 6h18 M3 12h18 M3 18h18',
  project:'M3 7h7l2-3h9v16H3Z M3 8h18',
  agent:'M4 4h16v12H9l-5 4Z M8 8h8 M8 12h5',
  tasks:'m3 6 2 2 3-4 M11 6h10 m-18 7 2 2 3-4 M11 13h10 M4 20h17',
  chat:'M3 3h16v12H8l-5 4Z M9 19h7l5 3V8',
  skills:'M5 4h11a3 3 0 0 1 3 3v13H8a3 3 0 0 1-3-3Z M5 17a3 3 0 0 1 3-3h11 M9 8h6',
  evals:'M9 3h6 M10 3v6l-5 9a2 2 0 0 0 1.7 3h10.6a2 2 0 0 0 1.7-3l-5-9V3 M7.5 14h9',
  settings:'M12 8a4 4 0 1 0 0 8 4 4 0 0 0 0-8 M12 2v3 m0 14v3 M2 12h3 m14 0h3 M5 5l2 2 m10 10 2 2 M5 19l2-2 M17 7l2-2',
  theme:'M12 3a9 9 0 1 0 0 18V3Z M12 3a9 9 0 0 1 0 18',
  logout:'M10 4H4v16h6 M9 12h12 m-5-5 5 5-5 5',
} as const;
function NavIcon({name}:{name:keyof typeof iconPaths}) {
  return <span className="primary-icon" aria-hidden="true"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round" focusable="false"><path d={iconPaths[name]}/></svg></span>;
}
