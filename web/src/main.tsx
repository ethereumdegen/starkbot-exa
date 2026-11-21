import { Component, type ReactNode } from 'react';
import { createRoot } from 'react-dom/client';
import { App } from './App';
import './styles.css';
class ApplicationBoundary extends Component<{children:ReactNode},{error:string}> {
  state={error:''};
  static getDerivedStateFromError(error:Error){return {error:error.message};}
  render(){return this.state.error?<main className="welcome"><h1>Workspace could not render</h1><p role="alert">{this.state.error}</p><p>Your durable work remains on the server. Reload to reconnect.</p><button onClick={()=>location.reload()}>Reload workspace</button></main>:this.props.children;}
}
const root=document.getElementById('root');
if(root)createRoot(root).render(<ApplicationBoundary><App/></ApplicationBoundary>);
