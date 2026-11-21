import { createContext, useContext, useState, type ReactNode } from 'react';
import { useLocation } from 'react-router-dom';
import { z } from 'zod';
import { api, native } from './transport';
import { projectListSchema, projectSchema, type Me } from './models';
import { ErrorNotice, Loading, useAction, useProjectNavigate, useResource } from './state';
import './Projects.css';
type Project=z.infer<typeof projectSchema>;
const ProjectContext=createContext<Project|null>(null);
export function useProject(){const project=useContext(ProjectContext);if(!project)throw new Error('Select a project first');return project;}
export function ProjectWorkspace({project,children}:{project:Project;children:ReactNode}){return <ProjectContext.Provider value={project}>{children}</ProjectContext.Provider>;}
export function ProjectPicker({me,refresh}:{me:Me;refresh:()=>Promise<void>}) {
  const projects=useResource('/api/v2/projects?limit=100',projectListSchema,undefined,undefined,'projects');
  const [name,setName]=useState('');const action=useAction();const navigate=useProjectNavigate();const location=useLocation();
  return <main className="workspace project-picker"><div className="eyebrow">Welcome, {me.user.display_name}</div><h1>Projects</h1>
    <p>Choose a project for its agent sessions, task boards and conversations.</p>
    <ErrorNotice message={projects.error||action.error}/><Loading loading={projects.loading}/>
    {projects.error&&<button disabled={action.busy} onClick={()=>void action.run(projects.refresh)}>Retry loading projects</button>}
    {!projects.loading&&!projects.error&&projects.data?.projects.length===0&&<p className="notice">You do not belong to a project yet. Create one below or ask a project admin for an invitation.</p>}
    <div className="project-grid">{projects.data?.projects.map(project=><button className="project-card" key={project.id} disabled={action.busy} onClick={()=>navigate(`/projects/${project.id}/agent`,{state:location.state})}><strong>{project.name}</strong><span>{project.role}</span></button>)}</div>
    {projects.hasMore&&<button disabled={action.busy} onClick={()=>void action.run(projects.loadMore)}>Load more projects</button>}
    {native?<p className="notice">Create projects in a browser signed in with Google. Native project keys can only open their authorized project and cannot create accounts or credentials.</p>:<form onSubmit={e=>{e.preventDefault();void action.run(async()=>{const project=await api('/api/v2/projects','POST',{name:name.trim()},undefined,projectSchema);await refresh();navigate(`/projects/${project.id}/agent`);});}}>
      <h2>Create a project</h2><label>Project name<input required maxLength={200} value={name} onChange={e=>setName(e.target.value)}/></label>
      <p className="muted">You become its admin. A matching chat channel is created automatically; no credentials or compute are needed.</p>
      <button className="primary" disabled={action.busy||!name.trim()}>Create project</button>
    </form>}
  </main>;
}
