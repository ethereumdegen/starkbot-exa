import { useEffect, useRef, useState } from 'react';
import { Link, useLocation, useNavigate, useParams } from 'react-router-dom';
import { z } from 'zod';
import { api, ApiError, errorText, uuid } from './transport';
import { boardListSchema, boardSnapshot, channelListSchema, channelSnapshot, date, memberSchema, messageSchema, projectListSchema, projectSchema, sessionSchema, type ChatMessage } from './models';
import { ErrorNotice, Loading, useAction, useOrg, useResource } from './state';
import { useSelectedProject } from './Projects';
const projectsSchema=projectListSchema;
const channelsSchema=channelListSchema,boardsSchema=boardListSchema,sessionsSchema=z.array(sessionSchema),membersSchema=z.array(memberSchema);
const historySchema=z.object({messages:z.array(messageSchema),has_more:z.boolean().optional(),next_before:z.string().nullish(),cursor:z.string()});
interface Pending {id:string;body:string;reply_to?:string;state:'sending'|'failed';error?:string}
export function ChatPage() {
  const {orgId,base,realtime,command,canWrite,me}=useOrg();const {channelId}=useParams();const navigate=useNavigate();
  const location=useLocation();const members=useResource(`${base}/members`,membersSchema);
  const selectedProject=useSelectedProject();
  const channels=useResource(`${base}/channels?limit=100`,channelsSchema,'org',orgId,'channels');const channel=useResource(channelId?`${base}/channels/${channelId}`:null,channelSnapshot,'channel',channelId);
  const [body,setBody]=useState('');const [reply,setReply]=useState<ChatMessage>();const [pending,setPending]=useState<Pending[]>([]);const [older,setOlder]=useState<ChatMessage[]>([]);const [hasMore,setHasMore]=useState(true);
  const [search,setSearch]=useState('');const [results,setResults]=useState<ChatMessage[]|null>(null);const [editing,setEditing]=useState<ChatMessage>();const [draft,setDraft]=useState('');const [linking,setLinking]=useState<ChatMessage>();const [presence,setPresence]=useState<Record<string,{name:string;until:number;typing:boolean}>>({});
  const [moreSearch,setMoreSearch]=useState(false);const resultQuery=useRef('');
  const action=useAction();const typingAt=useRef(0);const readAt=useRef('');
  useEffect(()=>{if(!channelId&&channels.data?.channels?.length)navigate(`/orgs/${orgId}/chat/${channels.data?.channels[0].id}`,{replace:true});},[channelId,channels.data?.channels,orgId,navigate]);
  useEffect(()=>{setBody('');setReply(undefined);setPending([]);setOlder([]);setHasMore(true);setResults(null);setEditing(undefined);setPresence({});readAt.current='';},[channelId]);
  useEffect(()=>{
    if(!realtime||!channelId)return;
    const expire=window.setInterval(()=>setPresence(values=>Object.fromEntries(Object.entries(values).filter(([,value])=>value.until>Date.now()))),1500);
    const unsubscribe=realtime.ephemeral(frame=>{
      if(frame.resource_id!==channelId)return;
      if(frame.type==='event'){
        const parsed=z.object({data:z.object({command_id:z.string().optional(),message:messageSchema.optional()})}).safeParse(frame.event);
        if(parsed.success){
          const {command_id,message}=parsed.data.data;
          if(command_id)setPending(current=>current.filter(item=>item.id!==command_id));
          if(message)setOlder(current=>current.map(item=>item.id===message.id&&item.version<=message.version?message:item));
        }
        return;
      }
      if(frame.type==='presence'){
        const parsed=z.array(z.object({user_id:z.string(),connections:z.number()})).safeParse(frame.users);
        if(parsed.success)setPresence(current=>Object.fromEntries(parsed.data.filter(user=>user.user_id!==me.user.id).map(user=>[user.user_id,{name:members.data?.find(member=>member.user_id===user.user_id)?.display_name||'Teammate',until:Date.now()+45000,typing:current[user.user_id]?.typing||false}])));
      }else if(frame.type==='ephemeral'&&frame.kind==='typing'&&typeof frame.user_id==='string'&&frame.user_id!==me.user.id){
        const id=frame.user_id;setPresence(current=>({...current,[id]:{name:members.data?.find(member=>member.user_id===id)?.display_name||'Teammate',until:Date.now()+6000,typing:true}}));
      }
    });
    return()=>{clearInterval(expire);unsubscribe();};
  },[channelId,realtime,me.user.id,members.data]);
  useEffect(()=>{const mark=()=>{const cursor=channel.data?.channel.last_position;if(channelId&&cursor&&cursor!==readAt.current&&document.visibilityState==='visible'){readAt.current=cursor;void command('chat.read',channelId,{position:cursor}).then(()=>channels.refresh()).catch(()=>{readAt.current='';});}};mark();document.addEventListener('visibilitychange',mark);return()=>document.removeEventListener('visibilitychange',mark);},[channel.data?.channel.last_position,channelId,command]);
  useEffect(()=>{const id=location.hash.replace('#message-','');if(!channelId||!z.string().uuid().safeParse(id).success)return;let live=true;void api(`${base}/channels/${channelId}/messages?reply_to=${id}`,'GET',undefined,undefined,historySchema).then(page=>{if(live){setOlder(current=>[...new Map([...current,...page.messages].map(message=>[message.id,message])).values()]);window.setTimeout(()=>document.getElementById(`message-${id}`)?.scrollIntoView({block:'center'}),0);}}).catch(reason=>{if(live)action.setError(errorText(reason));});return()=>{live=false;};},[location.hash,channelId,base]);
  const send=async(item:Pending)=>{setPending(values=>values.map(value=>value.id===item.id?{...value,state:'sending',error:undefined}:value));try{await command('chat.send',channelId!,{body:item.body,...(item.reply_to?{reply_to:item.reply_to}:{})},item.id);await channel.refresh();setPending(values=>values.filter(value=>value.id!==item.id));}catch(reason){setPending(values=>values.map(value=>value.id===item.id?{...value,state:'failed',error:errorText(reason)}:value));}};
  const messages=[...new Map([...older,...(channel.data?.messages||[])].map(message=>[message.id,message])).values()].sort((a,b)=>BigInt(a.position)<BigInt(b.position)?-1:1);
  const newSession=async(message?:ChatMessage)=>{
    const state=message?{context:`From #${channel.data?.channel.name}, ${message.author_name}:\n${message.body}`,chatMessage:message.id}:undefined;
    if(!selectedProject.data){navigate(`/orgs/${orgId}/projects`,{state:{...state,newSession:true}});return;}
    const project=await api(`${base}/projects/${selectedProject.data.id}`,'GET',undefined,undefined,projectSchema);
    const created=await api(`${base}/sessions`,'POST',{project_id:project.id},undefined,sessionSchema);
    if(!created.project_id)throw new Error('The created session has no project');
    navigate(`/orgs/${orgId}/projects/${created.project_id}/agent/${created.id}`,{state});
  };
  return <main className="workspace split"><aside className="sidebar"><div className="section-title"><h2>Channels</h2>{canWrite&&<button disabled={action.busy} onClick={()=>void action.run(()=>newSession())}>New session</button>}</div><ErrorNotice message={channels.error}/>{<ChannelDirectory channels={channels.data?.channels||[]} channelId={channelId}/>}{canWrite&&<form className="compact-form" onSubmit={e=>{e.preventDefault();const form=e.currentTarget;const name=String(new FormData(form).get('name')||'');void action.run(async()=>{const result=await command('channel.create',orgId,{name});form.reset();await channels.refresh();if(result.channel)navigate(`/orgs/${orgId}/chat/${result.channel.id}`);});}}><label>New channel<input name="name" required maxLength={80} placeholder="project-discussion"/></label><button disabled={action.busy}>Create channel</button></form>} {channels.hasMore && <button onClick={()=>void action.run(channels.loadMore)}>Load more channels</button>}</aside><section className="main-panel"><ErrorNotice message={action.error||channel.error}/><Loading loading={channel.loading&&!!channelId}/>{channel.data?<><header className="page-header"><div><h1># {channel.data.channel.name}</h1><div className="muted">{Object.values(presence).map(person=>person.name).join(', ')||(channel.data.channel.project_id?'Project conversation':'Organization conversation')}{channel.data.channel.project_id&&<> · <Link to={`/orgs/${orgId}/projects/${channel.data.channel.project_id}/agent`}>Open project</Link></>}</div></div><form className="search-form" onSubmit={e=>{e.preventDefault();void action.run(async()=>{const found=await api(`${base}/chat/search?q=${encodeURIComponent(search)}`,'GET',undefined,undefined,z.array(messageSchema));resultQuery.current=search;setResults(found);setMoreSearch(found.length>=50);});}}><label className="sr-only" htmlFor="chat-search">Search messages</label><input id="chat-search" value={search} onChange={e=>setSearch(e.target.value)} placeholder="Search team messages" required maxLength={500}/><button>Search</button>{results&&<button type="button" onClick={()=>setResults(null)}>Clear</button>}</form></header><div className="conversation" role="log" aria-label="Channel messages">{!results&&hasMore&&messages.length>0&&<button onClick={()=>void action.run(async()=>{const page=await api(`${base}/channels/${channelId}/messages?before=${encodeURIComponent(messages[0].position)}`,'GET',undefined,undefined,historySchema);setOlder(values=>[...page.messages,...values]);setHasMore(page.has_more??page.messages.length>0);})}>Load earlier messages</button>}{(results||messages).map(message=><article className="message" id={`message-${message.id}`} key={message.id}><div className="message-meta"><strong>{message.author_name}</strong><time>{date(message.created_at)}</time>{message.edited_at&&<span>edited</span>}{results&&<Link to={`/orgs/${orgId}/chat/${message.channel_id}#message-${message.id}`}>Open channel</Link>}</div>{message.reply_to&&<a className="reply-reference" href={`#message-${message.reply_to}`}>Reply to {messages.find(parent=>parent.id===message.reply_to)?.author_name||'earlier message'}</a>}<p className={message.deleted_at?'muted':'message-body'}>{message.deleted_at?'This message was deleted.':message.body}</p>{!message.deleted_at&&canWrite&&<div className="inline-actions"><button onClick={()=>setReply(message)}>Reply</button>{(message.author_id===me.user.id||me.organizations.find(org=>org.id===orgId)?.role==='admin'||me.organizations.find(org=>org.id===orgId)?.role==='owner')&&<><button onClick={()=>{setEditing(message);setDraft(message.body);}}>Edit</button><button onClick={()=>{if(confirm('Delete this message?'))void action.run(async()=>{await command('chat.delete',message.channel_id,{message_id:message.id,expected_version:message.version});await channel.refresh();});}}>Delete</button></>}<button onClick={()=>setLinking(message)}>Task / session links</button><button disabled={action.busy} onClick={()=>void action.run(()=>newSession(message))}>Send context to new session</button></div>}</article>)}{!results&&pending.map(item=><article className="message pending" key={item.id}><strong>{me.user.display_name}</strong><p>{item.body}</p><span role="status">{item.state==='sending'?'Sending…':item.error}</span>{item.state==='failed'&&<button onClick={()=>void send(item)}>Retry same message</button>}</article>)} {results&&results.length>0&&moreSearch&&<button onClick={()=>void action.run(async()=>{const page=await api(`${base}/chat/search?q=${encodeURIComponent(resultQuery.current)}&before=${results.at(-1)!.id}&limit=50`,'GET',undefined,undefined,z.array(messageSchema));setResults(current=>[...new Map([...(current||[]),...page].map(message=>[message.id,message])).values()]);setMoreSearch(page.length>=50);})}>Load more search results</button>}</div>{Object.values(presence).some(value=>value.typing)&&<div className="typing" role="status">{Object.values(presence).filter(value=>value.typing).map(value=>value.name).join(', ')} typing…</div>}{canWrite?<form className="composer" onSubmit={e=>{e.preventDefault();if(!body.trim())return;const item:Pending={id:uuid(),body,reply_to:reply?.id,state:'sending'};setPending(values=>[...values,item]);setBody('');setReply(undefined);void send(item);}}>{reply&&<div className="reply-preview">Reply to {reply.author_name}: {reply.body.slice(0,160)} <button type="button" onClick={()=>setReply(undefined)}>Cancel reply</button></div>}<label className="sr-only" htmlFor="message">Message</label><textarea id="message" required maxLength={32000} value={body} placeholder="Message your team. This does not invoke the agent." onChange={e=>{setBody(e.target.value);if(Date.now()-typingAt.current>2500){typingAt.current=Date.now();realtime?.send({type:'typing',stream:'channel',resource_id:channelId,data:{name:me.user.display_name}});}}}/><button className="primary">Send message</button> <label>Mention teammate<select value="" onChange={e=>setBody(current=>`${current}${current?' ':''}@${e.target.value} `)}><option value="">Choose a member</option>{members.data?.map(member=><option key={member.id} value={member.display_name||member.email||member.user_id}>{member.display_name||member.email||member.user_id}</option>)}</select></label></form>:<p className="muted">You have read-only access to this organization.</p>}</>:<div className="empty"><h1>Team conversations</h1><p>Select a channel or create the first conversation.</p></div>}</section>{editing&&<div className="modal-backdrop"><section className="modal" role="dialog" aria-modal="true" aria-label="Edit message"><h2>Edit message</h2><ErrorNotice message={action.error}/><label>Your draft<textarea value={draft} onChange={e=>setDraft(e.target.value)}/></label>{messages.find(message=>message.id===editing.id)?.version!==editing.version&&<div className="notice">This message changed. Your draft is preserved. Current version: <p>{messages.find(message=>message.id===editing.id)?.body}</p><button onClick={()=>setEditing(messages.find(message=>message.id===editing.id))}>Use current revision for reapply</button></div>}<button className="primary" disabled={action.busy} onClick={()=>void action.run(async()=>{await command('chat.edit',editing.channel_id,{message_id:editing.id,body:draft,expected_version:editing.version}).catch(async reason=>{if(reason instanceof ApiError){const current=messageSchema.safeParse(reason.detail.current);if(current.success)setOlder(values=>[...values.filter(value=>value.id!==current.data.id),current.data]);}await channel.refresh();throw reason;});await channel.refresh();setEditing(undefined);})}>Save draft</button><button onClick={()=>setEditing(undefined)}>Cancel</button></section></div>}{linking&&<MessageLinks message={linking} close={()=>setLinking(undefined)}/>}</main>;
}
function ChannelDirectory({channels,channelId}:{channels:z.infer<typeof channelListSchema>['channels'];channelId?:string}) {
  const {orgId}=useOrg();
  return <>{[{title:'Organization channels',project:false},{title:'Project channels',project:true}].map(group=><section key={group.title} aria-label={group.title}>
    <h3>{group.title}</h3>
    {channels.filter(item=>!!item.project_id===group.project).map(item=><div key={item.id}>
      <Link className={`resource-link ${item.id===channelId?'selected':''}`} to={`/orgs/${orgId}/chat/${item.id}`}>
        <span># {item.name}{item.project_id&&<small>Project</small>}</span>{Number(item.unread_count)>0&&<span className="badge">{item.unread_count}</span>}
      </Link>
      {item.project_id&&<Link to={`/orgs/${orgId}/projects/${item.project_id}/agent`}>Open project</Link>}
    </div>)}
  </section>)}</>;
}
function MessageLinks({message,close}:{message:ChatMessage;close:()=>void}) {
  const {base,orgId,command}=useOrg();const navigate=useNavigate();const selected=useSelectedProject();
  const projects=useResource(`${base}/projects?limit=100`,projectsSchema,'org',orgId,'projects');
  const [projectId,setProjectId]=useState('');const project=useResource(projectId?`${base}/projects/${projectId}`:null,projectSchema);
  const activeProject=project.data?.id===projectId?project.data:undefined;
  const boards=useResource(activeProject?`${base}/boards?project_id=${activeProject.id}&limit=100`:null,boardsSchema,undefined,undefined,'boards');
  const sessions=useResource(activeProject?`${base}/sessions?project_id=${activeProject.id}&limit=100`:null,sessionsSchema,undefined,undefined,'id');
  const [board,setBoard]=useState('');const [session,setSession]=useState('');
  const [createdTask,setCreatedTask]=useState<{id:string;boardId:string;projectId:string}>();
  const [title,setTitle]=useState(message.body.slice(0,100));const action=useAction();const contextCommand=useRef(uuid());
  useEffect(()=>{if(selected.data&&!projectId)setProjectId(selected.data.id);},[selected.data,projectId]);
  return <div className="modal-backdrop"><section className="modal" role="dialog" aria-modal="true" aria-label="Message task links">
    <h2>Connect this conversation</h2>
    <ErrorNotice message={action.error||projects.error||project.error||boards.error||sessions.error}/>
    <label>Project<select required value={projectId} onChange={e=>{setProjectId(e.target.value);setBoard('');setSession('');}}>
      <option value="">Choose a project</option>{selected.data&&!projects.data?.projects.some(item=>item.id===selected.data?.id)&&<option value={selected.data.id}>{selected.data.name}</option>}{projects.data?.projects.map(item=><option key={item.id} value={item.id}>{item.name}</option>)}
    </select></label>
    {projects.hasMore&&<button disabled={action.busy} onClick={()=>void action.run(projects.loadMore)}>Load more projects</button>}
    <Loading loading={!!projectId&&(project.loading||!!activeProject&&(boards.loading||sessions.loading))}/>
    <form onSubmit={e=>{e.preventDefault();void action.run(async()=>{
      if(!activeProject)throw new Error('Choose a valid project');
      const target=await api(`${base}/boards/${board}`,'GET',undefined,undefined,boardSnapshot);
      await api(`${base}/projects/${target.board.project_id}`,'GET',undefined,undefined,projectSchema);
      const result=await command('note.create',target.board.id,{title,body:message.body});
      if(!result.note)throw new Error('Server did not return the created task');
      await command('link.create',target.board.id,{note_id:result.note.id,chat_message_id:message.id});
      setCreatedTask({id:result.note.id,boardId:target.board.id,projectId:target.board.project_id});
    });}}>
      <label>Task title<input value={title} onChange={e=>setTitle(e.target.value)} required/></label>
      <label>Board<select value={board} onChange={e=>setBoard(e.target.value)} required disabled={!activeProject}>
        <option value="">Select board</option>{boards.data?.boards.filter(item=>item.project_id===activeProject?.id).map(item=><option value={item.id} key={item.id}>{item.name}</option>)}
      </select></label>
      {boards.hasMore&&<button type="button" onClick={()=>void action.run(boards.loadMore)}>Load more boards</button>}
      <button disabled={action.busy||!activeProject}>Create task from message</button>
    </form>
    {createdTask&&<Link to={`/orgs/${orgId}/projects/${createdTask.projectId}/boards/${createdTask.boardId}?note=${createdTask.id}`}>Open created task</Link>}
    <form onSubmit={e=>{e.preventDefault();void action.run(async()=>{
      const target=await api(`${base}/sessions/${session}`,'GET',undefined,undefined,sessionSchema);
      if(!target.project_id)throw new Error('This historical session has no project. Choose a project session instead.');
      const targetProject=await api(`${base}/projects/${target.project_id}`,'GET',undefined,undefined,projectSchema);
      await api(`${base}/sessions/${target.id}/messages`,'POST',{message:`Selected chat context (${message.id}):\n${message.body}`,command_id:contextCommand.current});
      close();navigate(`/orgs/${orgId}/projects/${targetProject.id}/agent/${target.id}`);
    });}}>
      <label>Send selected context to existing agent<select required value={session} onChange={e=>setSession(e.target.value)} disabled={!activeProject}>
        <option value="">Select idle session</option>{sessions.data?.filter(item=>item.project_id===activeProject?.id).map(item=><option value={item.id} key={item.id}>{item.title}</option>)}
      </select></label>
      <p className="muted">This explicitly starts a turn and may incur model costs. Busy sessions reject direct turns; queue from Agent instead.</p>
      <button disabled={action.busy||!activeProject}>Send context and start turn</button>
    </form>
    {sessions.hasMore&&<button onClick={()=>void action.run(sessions.loadMore)}>Load more sessions</button>}
    <AttachMessageTask message={message}/><button onClick={close}>Close</button>
  </section></div>;
}
function AttachMessageTask({message}:{message:ChatMessage}) {
  const {base,orgId,command}=useOrg();const [id,setId]=useState('');
  const [linked,setLinked]=useState<{id:string;board:string;project:string}>();const action=useAction();
  return <section><h3>Attach to an existing task</h3><ErrorNotice message={action.error}/><form onSubmit={e=>{e.preventDefault();void action.run(async()=>{
    const detail=await api(`${base}/notes/${encodeURIComponent(id)}`,'GET',undefined,undefined,z.object({note:z.object({id:z.string().uuid(),board_id:z.string().uuid()})}));
    const target=await api(`${base}/boards/${detail.note.board_id}`,'GET',undefined,undefined,boardSnapshot);
    const project=await api(`${base}/projects/${target.board.project_id}`,'GET',undefined,undefined,projectSchema);
    await command('link.create',target.board.id,{note_id:detail.note.id,chat_message_id:message.id});
    setLinked({id:detail.note.id,board:target.board.id,project:project.id});
  });}}><label>Task ID<input required value={id} onChange={e=>setId(e.target.value)}/></label><button disabled={action.busy}>Link message to task</button></form>{linked&&<Link to={`/orgs/${orgId}/projects/${linked.project}/boards/${linked.board}?note=${linked.id}`}>Open linked task</Link>}</section>;
}
