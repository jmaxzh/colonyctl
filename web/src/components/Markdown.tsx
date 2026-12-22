import type { ComponentProps } from 'react';
import { MarkdownRender } from '@douyinfe/semi-ui-19';
import styles from './Markdown.module.css';

type MarkdownComponents = NonNullable<ComponentProps<typeof MarkdownRender>['components']>;

const DefaultTable = MarkdownRender.defaultComponents.table;

const components: MarkdownComponents = {
  // Agent reports are short; Semi's table would paginate past 10 rows.
  table: (props: ComponentProps<typeof DefaultTable>) => (
    <DefaultTable {...props} size="small" pagination={false} />
  ),
};

/**
 * Renders agent-written Markdown with Semi's MarkdownRender in plain `md`
 * mode: agent output is untrusted, so MDX (JSX and `{expressions}`) is off.
 */
export function Markdown({ source, className }: { source: string; className?: string }) {
  return (
    <MarkdownRender
      className={`${styles.markdown} ${className ?? ''}`}
      format="md"
      raw={source}
      components={components}
    />
  );
}
