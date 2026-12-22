import ReactMarkdown, { type Components } from 'react-markdown';
import remarkGfm from 'remark-gfm';
import styles from './Markdown.module.css';

/**
 * Agent-written Markdown is untrusted (api.md §1): no raw HTML (react-markdown escapes
 * it), unsafe URLs are dropped by react-markdown's default URL check, links open in a
 * new tab without a referrer, and images are never loaded: they appear as links
 * (architecture §10).
 */
const components: Components = {
  a: ({ node: _node, href, children, ...props }) => (
    <a {...props} href={href} target="_blank" rel="noopener noreferrer nofollow">
      {children}
    </a>
  ),
  img: ({ src, alt }) => {
    const text = alt === undefined || alt === '' ? 'image' : `image: ${alt}`;
    if (typeof src !== 'string' || src === '') return <span className={styles.imageLink}>[{text}]</span>;
    return (
      <a className={styles.imageLink} href={src} target="_blank" rel="noopener noreferrer nofollow" title={src}>
        [{text}]
      </a>
    );
  },
  table: ({ node: _node, children, ...props }) => (
    <div className={styles.tableWrap}>
      <table {...props}>{children}</table>
    </div>
  ),
};

export function Markdown({ source, className }: { source: string; className?: string }) {
  return (
    <div className={`${styles.markdown} ${className ?? ''}`}>
      <ReactMarkdown remarkPlugins={[remarkGfm]} components={components} skipHtml>
        {source}
      </ReactMarkdown>
    </div>
  );
}
