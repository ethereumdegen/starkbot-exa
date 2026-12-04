import { createContext, useContext, type ReactNode } from 'react';
import { z } from 'zod';
import { projectSchema } from './models';
import './Projects.css';
type Project=z.infer<typeof projectSchema>;
const ProjectContext=createContext<Project|null>(null);
export function useProject(){const project=useContext(ProjectContext);if(!project)throw new Error('Select a project first');return project;}
export function ProjectWorkspace({project,children}:{project:Project;children:ReactNode}){return <ProjectContext.Provider value={project}>{children}</ProjectContext.Provider>;}
