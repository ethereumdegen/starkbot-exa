import { useEffect, useId, useRef, useState, type PointerEvent } from 'react';
import { Link, useLocation, useParams, useSearchParams } from 'react-router-dom';
import { z } from 'zod';
import { api, errorText, uuid, type Data } from './transport';
import { boardListSchema, boardSnapshot, date, memberSchema, noteDetail, sessionSchema, type Note } from './models';
import { ErrorNotice, Loading, SecondarySidebar, useAction, useMobileNavigation, useProjectNavigate, useProjectScope, useResource } from './state';
import { useProject } from './Projects';
import './Boards.css';
const boardsSchema=boardListSchema,membersSchema=z.array(memberSchema),sessionsSchema=z.array(sessionSchema);
const colors=['yellow','blue','green','pink','purple','orange'];
const placementFields: ('x'|'y'|'width'|'height')[]=['x','y','width','height'];
type Move = {note:Note;payload:Data;error?:string};
export function BoardsPage() {
 const {base,projectId,command,realtime,canWrite}=useProjectScope();const project=useProject();const {boardId}=useParams();const [params]=useSearchParams();const navigate=useProjectNavigate();const location=useLocation();const projectPath=`/projects/${project.id}`;
 const selectNote=(id?:string)=>{const next=new URLSearchParams(params);if(id)next.set('note',id);else next.delete('note');navigate({pathname:location.pathname,search:next.toString(),hash:location.hash});};
 const boards=useResource(`${base}/boards?limit=100`,boardsSchema,'project',projectId,'boards');const board=useResource(boardId?`${base}/boards/${boardId}?limit=100`:null,boardSnapshot,'board',boardId,'notes');
 const currentBoard=board.data&&board.data.board.id===boardId&&board.data.board.project_id===project.id?board.data:undefined;
 const boardMismatch=board.data&&board.data.board.id===boardId&&board.data.board.project_id!==project.id?board.data.board:undefined;
 const [phone,setPhone]=useState(()=>window.matchMedia('(max-width:800px), (max-width:1000px) and (pointer:coarse)').matches);
 const [view,setView]=useState(()=>window.matchMedia('(max-width:800px), (max-width:1000px) and (pointer:coarse)').matches?'kanban':'canvas');const [zoom,setZoom]=useState(1);const [showArchived,setShowArchived]=useState(false);const [moves,setMoves]=useState<Record<string,Move>>({});const [viewport,setViewport]=useState({x:0,y:0,width:0,height:0});const [dragging,setDragging]=useState<Record<string,{x:number;y:number;user:string;until:number}>>({});const canvas=useRef<HTMLDivElement>(null);const action=useAction();const dragAt=useRef(0);const cancelPointer=useRef<(()=>void)|null>(null);const positionedCanvas=useRef('');
 const [edits,setEdits]=useState<Record<string,Note>>({});
 useEffect(()=>{const media=window.matchMedia('(max-width:800px), (max-width:1000px) and (pointer:coarse)');const change=()=>setPhone(media.matches);media.addEventListener('change',change);return()=>media.removeEventListener('change',change);},[]);
 useEffect(()=>()=>{cancelPointer.current?.();},[boardId,project.id,view,zoom,canWrite]);
 useEffect(()=>{
  const element=canvas.current;if(!element||view!=='canvas'||!currentBoard)return;
  const measure=()=>setViewport({x:element.scrollLeft,y:element.scrollTop,width:element.clientWidth,height:element.clientHeight});
  const key=`${project.id}:${boardId}`;
  if(positionedCanvas.current!==key){
   positionedCanvas.current=key;
   const visible=currentBoard.notes.filter(note=>showArchived||!note.archived);
   if(visible.length&&!visible.some(note=>note.x*zoom<element.clientWidth&&note.y*zoom<element.clientHeight)){
    const first=visible.reduce((nearest,note)=>note.x+note.y<nearest.x+nearest.y?note:nearest);
    element.scrollTo({left:Math.max(0,first.x*zoom-24),top:Math.max(0,first.y*zoom-24)});
   }
  }else{
   element.scrollTo({left:viewport.x,top:viewport.y});
  }
  measure();const observer=new ResizeObserver(measure);observer.observe(element);return()=>observer.disconnect();
 },[view,boardId,project.id,currentBoard?.board.id]);
 useEffect(()=>{const first=boards.data?.boards.find(item=>item.project_id===project.id);if(!boardId&&first)navigate({pathname:`${projectPath}/tasks/${first.id}`,search:location.search,hash:location.hash},{replace:true});},[boardId,boards.data?.boards,project.id,projectPath,navigate]);
 useEffect(()=>{setMoves({});setEdits({});setDragging({});},[boardId,project.id]);
 useEffect(()=>{if(!realtime||!currentBoard)return;const off=realtime.ephemeral(frame=>{if(frame.type!=='ephemeral'||frame.kind!=='drag'||frame.resource_id!==currentBoard.board.id)return;const parsed=z.object({value:z.object({note_id:z.string(),x:z.number(),y:z.number()})}).safeParse(frame.data);if(parsed.success){const value=parsed.data.value;setDragging(current=>({...current,[value.note_id]:{x:value.x,y:value.y,user:typeof frame.user_id==='string'?frame.user_id:'Teammate',until:Date.now()+3000}}));}});const timer=window.setInterval(()=>setDragging(current=>Object.fromEntries(Object.entries(current).filter(([,entry])=>entry.until>Date.now()))),1000);return()=>{off();clearInterval(timer);};},[realtime,currentBoard?.board.id]);
 const notes=(currentBoard?.notes||[]).map(note=>{const placed=moves[note.id]?.note||note;const edit=edits[note.id];return edit?{...placed,title:edit.title,body:edit.body,color:edit.color,labels:edit.labels,checklist:edit.checklist,assignee_id:edit.assignee_id,due_date:edit.due_date}:placed;}).filter(note=>showArchived||!note.archived);
 const commit=async(note:Note,payload:Data)=>{
  const optimistic={...note,...payload};setMoves(current=>({...current,[note.id]:{note:optimistic,payload}}));
  try{await command('note.move',boardId!,{note_id:note.id,expected_placement_version:note.placement_version,...payload});await board.refresh();setMoves(current=>{const next={...current};delete next[note.id];return next;});}
  catch(reason){setMoves(current=>({...current,[note.id]:{note:optimistic,payload,error:errorText(reason)}}));void board.refresh().catch(()=>{});}
 };
 const pointer=(event:PointerEvent<HTMLElement>,note:Note,resize=false)=>{
  if(!canWrite||event.button!==0||!event.isPrimary)return;
  event.preventDefault();event.stopPropagation();cancelPointer.current?.();
  const element=event.currentTarget,pointerId=event.pointerId,startX=event.clientX,startY=event.clientY,previous=moves[note.id];let payload:Data={},active=false,finished=false;
  const cleanup=()=>{
   element.removeEventListener('pointermove',move);element.removeEventListener('pointerup',finish);element.removeEventListener('pointercancel',cancel);element.removeEventListener('lostpointercapture',cancel);
   if(element.hasPointerCapture(pointerId))element.releasePointerCapture(pointerId);
   cancelPointer.current=null;
  };
  const move=(e:globalThis.PointerEvent)=>{
   if(e.pointerId!==pointerId)return;
   if(!active&&Math.hypot(e.clientX-startX,e.clientY-startY)<6)return;
   active=true;const dx=(e.clientX-startX)/zoom,dy=(e.clientY-startY)/zoom;
   payload=resize?{width:Math.max(160,Math.min(1000,note.width+dx)),height:Math.max(120,Math.min(1000,note.height+dy))}:{x:Math.max(0,Math.min(100000,note.x+dx)),y:Math.max(0,Math.min(100000,note.y+dy))};
   setMoves(current=>({...current,[note.id]:{note:{...note,...payload},payload}}));
   if(!resize&&Date.now()-dragAt.current>80){dragAt.current=Date.now();realtime?.send({type:'drag',stream:'board',resource_id:boardId,data:{note_id:note.id,...payload}});}
  };
  const finish=(e:globalThis.PointerEvent)=>{if(e.pointerId!==pointerId||finished)return;finished=true;cleanup();if(active)void commit(note,payload);};
  const cancel=(e?:globalThis.PointerEvent)=>{if(finished||(e&&e.pointerId!==pointerId))return;finished=true;cleanup();if(active)setMoves(current=>{const next={...current};if(previous)next[note.id]=previous;else delete next[note.id];return next;});};
  cancelPointer.current=cancel;
  element.addEventListener('pointermove',move);element.addEventListener('pointerup',finish);element.addEventListener('pointercancel',cancel);element.addEventListener('lostpointercapture',cancel);
  element.setPointerCapture(pointerId);
 };
 const createNote=async(text:string,column?:string)=>{
  const body=text.trim();
  let title='',length=0;
  for(const character of body){if(character==='\n'||character==='\r'||length===300)break;title+=character;length++;}
  const result=await command('note.create',boardId!,{title,body,color:'yellow',x:viewport.x/zoom+40,y:viewport.y/zoom+40,...(column?{column_id:column}:{})});
  if(result.note){const note=result.note;board.setData(current=>current&&current.board.id===boardId&&current.board.project_id===project.id?{...current,notes:[...current.notes.filter(item=>item.id!==note.id),note]}:current);}
  void board.refresh().catch(()=>{});
 };
 const sorted=(column:string)=>notes.filter(note=>note.column_id===column).sort((a,b)=>BigInt(a.rank)<BigInt(b.rank)?-1:1);
 const taskCard=(note:Note)=><><div className="note-title">{view==='canvas'&&canWrite&&<button className="note-drag-handle" aria-label={`Move ${note.title}; drag this handle or use arrow keys on the task`} onPointerDown={event=>pointer(event,note)}>⠿</button>}<strong>{note.title}</strong><button className="task-open" aria-label={`Open ${note.title}`} aria-expanded={params.get('note')===note.id} onClick={()=>selectNote(note.id)}>Open</button></div>{note.body.trim()!==note.title.trim()&&<p>{note.body.slice(0,220)}</p>}<div className="note-tags">{note.labels.map(label=><span key={label}>{label}</span>)}{note.due_date&&<time>{note.due_date.slice(0,10)}</time>}{note.archived&&<span>Archived</span>}</div>{view==='kanban'&&canWrite&&<><label className="sr-only" htmlFor={`column-${note.id}`}>Move {note.title} to column</label><select id={`column-${note.id}`} value={note.column_id} onChange={e=>{if(e.target.value!==note.column_id)void commit(note,{column_id:e.target.value});}}>{currentBoard?.columns.map(column=><option key={column.id} value={column.id}>{column.name}</option>)}</select><div className="inline-actions"><button onClick={()=>{const previous=sorted(note.column_id);const index=previous.findIndex(item=>item.id===note.id);if(index>0)void commit(note,{column_id:note.column_id,before_id:previous[index-1].id});}}>Move earlier</button><button onClick={()=>{const next=sorted(note.column_id);const index=next.findIndex(item=>item.id===note.id);if(index>=0&&index<next.length-1)void commit(note,{column_id:note.column_id,after_id:next[index+1].id});}}>Move later</button></div></>}{moves[note.id]?.error&&<div className="move-conflict" role="alert"><p>Move not saved: {moves[note.id].error}. Your proposed placement is retained.</p><button onClick={()=>{const current=board.data?.notes.find(item=>item.id===note.id);if(current)void commit(current,moves[note.id].payload);}}>Reapply to current revision</button><button onClick={()=>setMoves(current=>{const next={...current};delete next[note.id];return next;})}>Use server placement</button></div>}{view==='canvas'&&canWrite&&<button className="resize-handle" aria-label={`Resize ${note.title}; use details for numeric dimensions`} onPointerDown={e=>pointer(e,note,true)}>↘</button>}</>;
 return <main className="workspace split board-workspace">
  <SecondarySidebar label="Task boards"><h2>Task boards</h2><ErrorNotice message={boards.error}/>
   {boards.data?.boards.filter(item=>item.project_id===project.id).map(item=><Link className={`resource-link ${item.id===boardId?'selected':''}`} to={`${projectPath}/tasks/${item.id}`} key={item.id}>{item.name}</Link>)}
   {canWrite&&<form className="compact-form" onSubmit={e=>{e.preventDefault();const form=e.currentTarget;const name=String(new FormData(form).get('name')||'');void action.run(async()=>{const created=await command('board.create',projectId,{name});await boards.refresh();form.reset();if(created.board)navigate(`/projects/${created.board.project_id}/tasks/${created.board.id}`);});}}><label>New board<input name="name" required maxLength={120}/></label><button disabled={action.busy}>Create board</button></form>}
   {boards.hasMore&&<button onClick={()=>void action.run(boards.loadMore)}>Load more boards</button>}</SecondarySidebar>
  <section className="main-panel board-panel"><ErrorNotice message={action.error||board.error}/><Loading loading={board.loading&&!!boardId}/>
   {boardMismatch?<div className="empty" role="alert"><h1>Board belongs to another project</h1><p>This board is not in {project.name}. Open its project to view and edit it.</p><Link className="button" to={{pathname:`/projects/${boardMismatch.project_id}/tasks/${boardMismatch.id}`,search:location.search,hash:location.hash}}>Open board in its project</Link></div>:currentBoard?<>
    <header className="page-header"><div><h1>{currentBoard.board.name}</h1><p className="muted">Capture a task. Add the details when you need them.</p></div><div className="toolbar"><div className="segmented" role="group" aria-label="Board view"><button aria-pressed={view==='canvas'} onClick={()=>setView('canvas')}>Canvas</button><button aria-pressed={view==='kanban'} onClick={()=>setView('kanban')}>Kanban</button></div><label className="check"><input type="checkbox" checked={showArchived} onChange={e=>setShowArchived(e.target.checked)}/>Archived</label>{view==='canvas'&&<label>Zoom<select value={zoom} onChange={e=>setZoom(Number(e.target.value))}>{[0.5,0.75,1,1.25,1.5].map(value=><option key={value} value={value}>{value*100}%</option>)}</select></label>} {board.hasMore&&<button onClick={()=>void action.run(board.loadMore)}>Load more tasks</button>}</div></header>
    {canWrite&&<QuickAddTask key={`${boardId}:quick-add`} onCreate={text=>createNote(text)}/>}
    {view==='canvas'?<>
     <div className="canvas-tools"><p className="canvas-help">Swipe or scroll to pan. Drag the dotted handle to move and the corner to resize. Focus a task: arrows move (Shift: 50px), Enter opens details.</p><label>Find task<select value="" onChange={event=>{const note=notes.find(item=>item.id===event.target.value);if(note)canvas.current?.scrollTo({left:Math.max(0,note.x*zoom-24),top:Math.max(0,note.y*zoom-24)});}}><option value="">Jump to a task…</option>{notes.map(note=><option key={note.id} value={note.id}>{note.title||'Untitled task'}</option>)}</select></label></div>
     <div className="canvas-scroll" ref={canvas} onScroll={e=>setViewport({x:e.currentTarget.scrollLeft,y:e.currentTarget.scrollTop,width:e.currentTarget.clientWidth,height:e.currentTarget.clientHeight})}><div className="canvas-space" style={{width:Math.max(2400,...notes.map(note=>note.x+note.width+400))*zoom,height:Math.max(1600,...notes.map(note=>note.y+note.height+400))*zoom}}><div className="canvas-scaled" style={{transform:`scale(${zoom})`}}>
      {notes.filter(note=>note.x*zoom<(viewport.x+viewport.width+500)&&(note.x+note.width)*zoom>viewport.x-500&&note.y*zoom<(viewport.y+viewport.height+500)&&(note.y+note.height)*zoom>viewport.y-500).map(note=><article tabIndex={0} role="group" data-note-id={note.id} aria-label={`${note.title}. Use arrows to move and Enter for details.`} className={`sticky color-${colors.includes(note.color)?note.color:'yellow'} ${moves[note.id]?'pending':''} ${params.get('note')===note.id?'task-selected':''}`} key={note.id} style={{left:note.x,top:note.y,width:note.width,height:note.height}} onKeyDown={e=>{if(e.target!==e.currentTarget)return;if(e.key==='Enter'){selectNote(note.id);return;}if(!canWrite||!['ArrowUp','ArrowDown','ArrowLeft','ArrowRight'].includes(e.key))return;e.preventDefault();const step=e.shiftKey?50:10;void commit(note,{x:Math.max(0,note.x+(e.key==='ArrowRight'?step:e.key==='ArrowLeft'?-step:0)),y:Math.max(0,note.y+(e.key==='ArrowDown'?step:e.key==='ArrowUp'?-step:0))});}}>{taskCard(note)}</article>)}
      {Object.entries(dragging).map(([id,value])=><div key={id} className="drag-ghost" style={{left:value.x,top:value.y}}>Teammate moving task</div>)}
     </div></div></div>
    </>:<div className="kanban">
     {currentBoard.columns.map((column,index)=><section className="kanban-column" key={column.id} aria-label={column.name} onDragOver={e=>e.preventDefault()} onDrop={e=>{e.preventDefault();const id=e.dataTransfer.getData('text/plain');const note=notes.find(item=>item.id===id);if(note&&canWrite&&note.column_id!==column.id)void commit(note,{column_id:column.id});}}>
      <header><h2>{column.name} <span className="badge">{sorted(column.id).length}</span></h2>{canWrite&&<details><summary>Column actions</summary><button onClick={()=>{const name=prompt('Column name',column.name);if(name)void action.run(async()=>{await command('column.update',boardId!,{column_id:column.id,name,expected_version:column.version});await board.refresh();});}}>Rename</button>{index>0&&<button onClick={()=>void action.run(async()=>{await command('column.move',boardId!,{column_id:column.id,expected_version:column.version,before_id:currentBoard.columns[index-1].id});await board.refresh();})}>Move left</button>}{currentBoard.columns.length>1&&<button onClick={()=>{const target=currentBoard.columns.find(item=>item.id!==column.id);if(!target)return;const count=sorted(column.id).length;if(confirm(count?`Delete column? Its ${count===1?'task moves':`${count} tasks move`} to ${target.name}.`:'Delete this empty column?'))void action.run(async()=>{await command('column.delete',boardId!,{column_id:column.id,expected_version:column.version,move_to_column_id:target.id});await board.refresh();});}}>Delete column</button>}</details>}</header>
      {sorted(column.id).map(note=><article data-note-id={note.id} className={`kanban-card color-${colors.includes(note.color)?note.color:'yellow'} ${params.get('note')===note.id?'task-selected':''}`} key={note.id} draggable={canWrite&&!phone} onDragStart={e=>e.dataTransfer.setData('text/plain',note.id)}>{taskCard(note)}</article>)}
      {canWrite&&<QuickAddTask key={`${boardId}:${column.id}`} compact onCreate={text=>createNote(text,column.id)}/>}
     </section>)}
     {canWrite&&<button className="add-column" onClick={()=>{const name=prompt('Column name');if(name)void action.run(async()=>{await command('column.create',boardId!,{name});await board.refresh();});}}>Add column</button>}
    </div>}
   </>:<div className="empty"><h1>Make work visible</h1><p>Select a board or create your team's first canvas.</p></div>}
  </section>
  {params.get('note')&&currentBoard&&<TaskSidebar key={`${project.id}:${currentBoard.board.id}:${params.get('note')}`} id={params.get('note')!} boardId={currentBoard.board.id} columns={currentBoard.columns} close={()=>selectNote()} refreshed={board.refresh} optimistic={note=>setEdits(current=>{const next={...current};const id=params.get('note')!;if(note)next[id]=note;else delete next[id];return next;})}/>}
 </main>;
}

function QuickAddTask({onCreate,compact=false}:{onCreate:(text:string)=>Promise<void>;compact?:boolean}) {
 const [text,setText]=useState('');const [open,setOpen]=useState(!compact);const [saving,setSaving]=useState(false);const [error,setError]=useState('');
 const mobile=useMobileNavigation();
 const field=useRef<HTMLTextAreaElement>(null);const trigger=useRef<HTMLButtonElement>(null);const submitting=useRef(false);const id=useId();
 useEffect(()=>{if(compact&&open)field.current?.focus();},[compact,open]);
 const submit=async()=>{
  if(!text.trim()||submitting.current)return;
  submitting.current=true;setSaving(true);setError('');
  try{await onCreate(text);setText('');}
  catch(reason){setError(errorText(reason));}
  finally{submitting.current=false;setSaving(false);requestAnimationFrame(()=>field.current?.focus());}
 };
 if(!open)return <button ref={trigger} className="task-quick-add-toggle" onClick={()=>setOpen(true)}>+ Add task</button>;
 return <form className={`task-quick-add ${compact?'task-quick-add-compact':''}`} aria-label="Add a task" onSubmit={event=>{event.preventDefault();void submit();}}>
  <label className="sr-only" htmlFor={id}>Task text</label>
  <textarea id={id} ref={field} rows={compact?3:1} enterKeyHint="enter" value={text} maxLength={64000} disabled={saving} placeholder="Add a task…" onChange={event=>setText(event.target.value)} onKeyDown={event=>{
   if(event.nativeEvent.isComposing||event.nativeEvent.keyCode===229)return;
   if(event.key==='Enter'&&!event.shiftKey&&!mobile){event.preventDefault();void submit();}
   if(event.key==='Escape'&&compact&&!saving){event.preventDefault();setOpen(false);requestAnimationFrame(()=>trigger.current?.focus());}
  }}/>
  <div className="task-quick-add-actions"><button className="primary" disabled={saving||!text.trim()}>{saving?'Adding…':'Add task'}</button>{compact&&<button type="button" disabled={saving} onClick={()=>{setOpen(false);requestAnimationFrame(()=>trigger.current?.focus());}}>Cancel</button>}</div>
  {error&&<p className="task-quick-add-error" role="alert">{error}</p>}
 </form>;
}

function TaskSidebar({id,boardId,columns,close,refreshed,optimistic}:{id:string;boardId:string;columns:{id:string;name:string}[];close:()=>void;refreshed:()=>Promise<void>;optimistic:(note:Note|null)=>void}) {
 const {projectId,base,command,canWrite}=useProjectScope();const project=useProject();const navigate=useProjectNavigate();const detail=useResource(`${base}/notes/${id}`,noteDetail,'board',boardId);const members=useResource(`${base}/members`,membersSchema);const sessions=useResource(`${base}/sessions?limit=100`,sessionsSchema,undefined,undefined,'id');const [draft,setDraft]=useState<Note>();const [baseVersion,setBaseVersion]=useState(0);const [comment,setComment]=useState('');const [session,setSession]=useState('');const [message,setMessage]=useState('');const [saving,setSaving]=useState(false);const action=useAction();
 const currentDetail=detail.data?.note.id===id&&detail.data.note.board_id===boardId?detail.data:undefined;
 const [placementRevision,setPlacementRevision]=useState<number>();
 const sidebar=useRef<HTMLElement>(null);const closeRef=useRef(close);closeRef.current=close;const [mobile,setMobile]=useState(()=>window.matchMedia('(max-width:800px), (max-width:1000px) and (pointer:coarse)').matches);
 useEffect(()=>{const media=window.matchMedia('(max-width:800px), (max-width:1000px) and (pointer:coarse)');const change=()=>setMobile(media.matches);media.addEventListener('change',change);return()=>media.removeEventListener('change',change);},[]);
 useEffect(()=>{if(!mobile)return;const overflow=document.body.style.overflow;document.body.style.overflow='hidden';return()=>{document.body.style.overflow=overflow;};},[mobile]);
 useEffect(()=>{if(action.error||detail.error)sidebar.current?.querySelector<HTMLElement>('.notice.error')?.scrollIntoView({block:'nearest'});},[action.error,detail.error]);
 useEffect(()=>{
  const panel=sidebar.current;if(!panel)return;const previous=document.activeElement instanceof HTMLElement?document.activeElement:null;
  panel.focus({preventScroll:true});
  const controls=()=>[...panel.querySelectorAll<HTMLElement>('button:not(:disabled),input:not(:disabled),textarea:not(:disabled),select:not(:disabled),summary,a[href]')].filter(element=>element.getClientRects().length);
  const keys=(event:KeyboardEvent)=>{
   if(event.key==='Escape'&&(mobile||panel.contains(event.target as Node))){event.preventDefault();closeRef.current();}
   if(mobile&&event.key==='Tab'){const items=controls();const first=items[0],last=items.at(-1);if(event.shiftKey&&(document.activeElement===first||document.activeElement===panel)){event.preventDefault();last?.focus();}else if(!event.shiftKey&&(document.activeElement===last||document.activeElement===panel)){event.preventDefault();first?.focus();}}
  };
  const focus=(event:FocusEvent)=>{if(mobile&&event.target instanceof Node&&!panel.contains(event.target))panel.focus({preventScroll:true});};
  document.addEventListener('keydown',keys);document.addEventListener('focusin',focus);
  return()=>{document.removeEventListener('keydown',keys);document.removeEventListener('focusin',focus);const opener=document.querySelector<HTMLButtonElement>(`[data-note-id="${id}"] .task-open`);(opener||(previous?.isConnected?previous:null)||document.querySelector<HTMLButtonElement>('.board-panel .segmented button'))?.focus({preventScroll:true});};
 },[id,mobile]);
 useEffect(()=>{if(currentDetail&&!draft){setDraft(currentDetail.note);setBaseVersion(currentDetail.note.version);setPlacementRevision(currentDetail.note.placement_version);}},[currentDetail,draft]);
 const update=(value:Partial<Note>)=>setDraft(current=>current?{...current,...value}:current);
 return <aside ref={sidebar} className="side-panel task-sidebar" role={mobile?'dialog':undefined} aria-modal={mobile?true:undefined} aria-labelledby="task-heading" tabIndex={-1}>
  <header className="side-panel-header"><div><span className="side-panel-eyebrow">On the board</span><h2 id="task-heading">Task details</h2></div><button onClick={close} aria-label="Close task details">×</button></header>
  <div className="side-panel-content">
  <ErrorNotice message={action.error||detail.error}/><Loading loading={detail.loading}/>
  {detail.data&&!currentDetail&&<ErrorNotice message="This task does not belong to the selected board. Open it from its own board."/>}
  {draft&&currentDetail&&<>
   {canWrite&&<label className="task-column-control">Move to column<select value={currentDetail.note.column_id} disabled={action.busy||placementRevision===undefined} onChange={event=>{const columnId=event.target.value;if(columnId===currentDetail.note.column_id)return;void action.run(async()=>{await command('note.move',boardId,{note_id:id,expected_placement_version:placementRevision,column_id:columnId}).then(result=>{if(result.note)setPlacementRevision(result.note.placement_version);}).catch(async reason=>{await detail.refresh();throw reason;});await Promise.all([detail.refresh(),refreshed()]);});}}>{columns.map(column=><option key={column.id} value={column.id}>{column.name}</option>)}</select><span>Changes the column immediately. Your content draft is kept.</span></label>}
   <form onSubmit={e=>{e.preventDefault();(setSaving(true),optimistic(draft));void action.run(async()=>{await command('note.update',boardId,{note_id:id,expected_version:baseVersion,title:draft.title,body:draft.body,color:draft.color,assignee_id:draft.assignee_id||null,due_date:draft.due_date||null,labels:draft.labels,checklist:draft.checklist}).catch(async reason=>{await detail.refresh();throw reason;});await Promise.all([detail.refresh(),refreshed()]);setBaseVersion(baseVersion+1);}).finally(()=>{setSaving(false);optimistic(null);});}}>
    <fieldset disabled={!canWrite||saving}><legend className="sr-only">Task content</legend>
     <label>Title<input required value={draft.title} maxLength={300} onChange={e=>update({title:e.target.value})}/></label><label>Description<textarea value={draft.body} onChange={e=>update({body:e.target.value})} rows={6}/></label>
     <details className="task-extra-fields"><summary>More details</summary>
     <div className="form-row"><label>Color<select value={draft.color} onChange={e=>update({color:e.target.value})}>{colors.map(color=><option key={color}>{color}</option>)}</select></label><label>Assignee<select value={draft.assignee_id||''} onChange={e=>update({assignee_id:e.target.value||null})}><option value="">Unassigned</option>{members.data?.map(member=><option key={member.user_id} value={member.user_id}>{member.display_name||member.email||member.user_id}</option>)}</select></label><label>Due date<input type="date" value={draft.due_date?.slice(0,10)||''} onChange={e=>update({due_date:e.target.value||null})}/></label></div>
     <label>Labels (comma separated)<input defaultValue={draft.labels.join(', ')} onChange={e=>update({labels:e.target.value.split(',').map(value=>value.trim()).filter(Boolean)})}/></label>
     <h3>Checklist</h3>{draft.checklist.map(item=><div className="checklist-item" key={item.id}><input aria-label={`Complete ${item.text}`} type="checkbox" checked={item.checked} onChange={e=>update({checklist:draft.checklist.map(value=>value.id===item.id?{...value,checked:e.target.checked}:value)})}/><input aria-label="Checklist item text" value={item.text} onChange={e=>update({checklist:draft.checklist.map(value=>value.id===item.id?{...value,text:e.target.value}:value)})}/><button type="button" onClick={()=>update({checklist:draft.checklist.filter(value=>value.id!==item.id)})}>Remove</button></div>)}
     <button type="button" onClick={()=>update({checklist:[...draft.checklist,{id:uuid(),text:'',checked:false}]})}>Add checklist item</button>
     </details>
    </fieldset>
    {currentDetail.note.version!==baseVersion&&<div className="notice conflict" role="alert"><h3>A teammate changed this task</h3><p>Your draft has not been overwritten. Compare with the current content:</p><strong>{currentDetail.note.title}</strong><pre className="prose">{currentDetail.note.body}</pre><button type="button" onClick={()=>setBaseVersion(currentDetail.note.version)}>Keep my draft, reapply to current revision</button><button type="button" onClick={()=>{setDraft(currentDetail.note);setBaseVersion(currentDetail.note.version);}}>Replace draft with current task</button></div>}
    {canWrite&&<button className="primary" disabled={saving}>Save task draft</button>}
   </form>
   <details><summary>Placement and dimensions</summary>
    <form onSubmit={e=>{e.preventDefault();if(!canWrite)return;const data=new FormData(e.currentTarget);void action.run(async()=>{await command('note.move',boardId,{note_id:id,expected_placement_version:placementRevision,x:Number(data.get('x')),y:Number(data.get('y')),width:Number(data.get('width')),height:Number(data.get('height'))}).then(result=>{if(result.note)setPlacementRevision(result.note.placement_version);return result;}).catch(async reason=>{await detail.refresh();throw reason;});await Promise.all([detail.refresh(),refreshed()]);});}}>
     <div className="form-row">{placementFields.map(field=><label key={field}>{field}<input name={field} type="number" readOnly={!canWrite} min={field==='width'?160:field==='height'?120:0} max={field==='width'||field==='height'?1000:100000} defaultValue={currentDetail.note[field]} required/></label>)}</div>{canWrite&&<button disabled={action.busy}>Save placement</button>}
    </form>
    {placementRevision!==currentDetail.note.placement_version&&<div className="notice" role="alert">Placement changed; your numeric draft is retained. Current position: {currentDetail.note.x}, {currentDetail.note.y}; size: {currentDetail.note.width} × {currentDetail.note.height}.<button type="button" onClick={()=>setPlacementRevision(currentDetail.note.placement_version)}>Reapply draft to current placement revision</button></div>}
   </details>
   <details className="task-linked-context"><summary>Linked context</summary>
    {currentDetail.links.messages.map(item=><Link key={item.id} to={`/projects/${projectId}/chat/${item.channel_id}#message-${item.id}`}>Chat · {item.body.slice(0,100)}</Link>)}
    {currentDetail.links.sessions.map(item=><Link key={item.id} to={`/projects/${item.project_id}/agent/${item.id}`}>Agent · {item.title}</Link>)}
    {canWrite&&<>
     <button className="button" disabled={action.busy} onClick={()=>void action.run(async()=>{const created=await api(`${base}/sessions`,'POST',{task_id:id},undefined,sessionSchema);navigate(`/projects/${project.id}/agent/${created.id}`);})}>Start coding from task</button>
     <ErrorNotice message={sessions.error}/>
     <form onSubmit={e=>{e.preventDefault();void action.run(async()=>{await command('link.create',boardId,{note_id:id,session_id:session});await detail.refresh();setSession('');});}}>
      <label>Attach existing session<select required value={session} onChange={e=>setSession(e.target.value)}><option value="">Select session</option>{sessions.data?.filter(item=>item.project_id===project.id).map(item=><option key={item.id} value={item.id}>{item.title}</option>)}</select>{sessions.hasMore&&<button type="button" onClick={()=>void action.run(sessions.loadMore)}>Load more sessions</button>}</label><button>Attach session</button>
     </form>
     <form onSubmit={e=>{e.preventDefault();void action.run(async()=>{await command('link.create',boardId,{note_id:id,chat_message_id:message});await detail.refresh();setMessage('');});}}><label>Attach chat message ID<input required value={message} onChange={e=>setMessage(e.target.value)}/></label><button>Attach message</button></form>
    </>}
   </details>
   <section><h3>Comments</h3>{currentDetail.comments.map(item=><article className="comment" key={item.id}><strong>{item.author_name}</strong><time>{date(item.created_at)}</time><p>{item.body}</p></article>)}{canWrite&&<form onSubmit={e=>{e.preventDefault();void action.run(async()=>{await command('note.comment',boardId,{note_id:id,body:comment});setComment('');await detail.refresh();});}}><label>Add a comment<textarea required value={comment} onChange={e=>setComment(e.target.value)}/></label><button disabled={action.busy}>Post comment</button></form>}</section>
   {canWrite&&<button className="danger" onClick={()=>void action.run(async()=>{await command('note.archive',boardId,{note_id:id,expected_version:currentDetail.note.version,archived:!currentDetail.note.archived});await refreshed();close();})}>{currentDetail.note.archived?'Restore task':'Archive task'}</button>}
  </>}
  </div>
 </aside>;
}
