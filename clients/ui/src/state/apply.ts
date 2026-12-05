// 把单条实时事件合并进会话列表、队列与提示。

import type { EventEnvelope, QueuedMessage, Session } from "../protocol";

export interface LiveData {
  sessions: Session[];
  events: EventEnvelope[];
  queues: Record<string, QueuedMessage[]>;
  notice: string | null;
}

export function applyEnvelope(
  data: LiveData,
  envelope: EventEnvelope,
  view: { query: string; archived: boolean },
): LiveData {
  if (data.events.some((item) => item.seq === envelope.seq)) return data;
  const events = [...data.events, envelope].sort((left, right) => left.seq - right.seq);
  let sessions = data.sessions;
  let queues = data.queues;
  let notice = data.notice;
  const event = envelope.event;
  if (event.type === "session_updated") {
    sessions = placeSession(sessions, event.session, view);
  } else if (event.type === "queue_updated" && envelope.session_id) {
    queues = { ...queues, [envelope.session_id]: event.queue };
  } else if (event.type === "context_updated" && envelope.session_id) {
    sessions = sessions.map((session) =>
      session.id === envelope.session_id
        ? { ...session, context_used: event.used, context_limit: event.limit }
        : session,
    );
  } else if (event.type === "notice") {
    notice = event.body ? `${event.title}：${event.body}` : event.title;
  } else if (event.type === "approval_requested") {
    notice = `待审批：${event.request.tool_name}`;
  }
  return { sessions, events, queues, notice };
}

function placeSession(list: Session[], session: Session, view: { query: string; archived: boolean }): Session[] {
  const needle = view.query.trim().toLowerCase();
  const matched =
    session.archived === view.archived &&
    (needle.length === 0 || `${session.title} ${session.cwd} ${session.model}`.toLowerCase().includes(needle));
  const rest = list.filter((item) => item.id !== session.id);
  const next = matched ? [session, ...rest] : rest;
  return next.sort((left, right) => right.updated_at - left.updated_at);
}
