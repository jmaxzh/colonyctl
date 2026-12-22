/** Link to a job's drawer that keeps the other query parameters (such as `theme`). */
export function jobHref(id: number): string {
  const url = new URL(window.location.href);
  url.searchParams.set('job', String(id));
  return `${url.pathname}${url.search}`;
}
