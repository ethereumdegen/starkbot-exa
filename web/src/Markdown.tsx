import ReactMarkdown, { type Components } from 'react-markdown';
import remarkGfm from 'remark-gfm';
const remarkPlugins=[remarkGfm];
const components:Components={a:({node:_node,href,children,...props})=><a {...props} href={href} target="_blank" rel="noopener noreferrer nofollow">{children}</a>};
/** Renders untrusted markdown: raw HTML is dropped and react-markdown's default URL transform strips unsafe protocols. */
export function Markdown({text}:{text:string}){return <div className="markdown"><ReactMarkdown remarkPlugins={remarkPlugins} skipHtml components={components}>{text}</ReactMarkdown></div>;}
