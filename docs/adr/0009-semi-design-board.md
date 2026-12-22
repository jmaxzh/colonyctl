# 0009. Semi Design for the board

- Status: Accepted
- Date: 2026-12-21

## Context
Hand-made boards were judged amateurish. The look the users like is Feishu (Lark) and GitLab. We need grouped tables,
side drawers, timelines, Markdown rendering and code highlighting, light and dark themes, English and Chinese.

## Decision
Use Semi Design (MIT, React). Theme it through CSS variables: Feishu palette and status-colour meaning, GitLab table and
job-log patterns (row separators only, light status badges with icons, right-aligned numbers). The board only views
and stops.

## Alternatives considered
Ant Design v6 (fallback; needs heavy overrides to avoid the stock admin look), Arco Design (closest to Feishu but
maintenance has slowed since 2025-04), GitLab UI (Vue 2 only), shadcn/ui (missing components; back to hand-rolling).
