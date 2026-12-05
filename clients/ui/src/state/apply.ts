// 把一批实时事件按 O(1) 顺序追加合并进会话列表、队列、未读集合与提示。

import type { EventEnvelope, QueuedMessage, Session } from "../protocol";

export interface LiveData {
  sessions: Session[];
  events: EventEnvelope[];
  queues: Record<string, QueuedMessage[]>;
  unread: string[];
  notice: string | null;
}

export function applyEnvelopes(
  data: LiveData,
  batch: EventEnvelope[],
  activeId: string | null,
): LiveData {
  if (batch.length === 0) return data;
  let events: EventEnvelope[] = data.events;
  let cloned = false;
  let needSort = false;
  let sessions = data.sessions;
  let queues = data.queues;
  let unread = data.unread;
  let notice = data.notice;

  for (const envelope of batch) {
    const last = events[events.length - 1];
    if (last && envelope.seq <= last.seq) {
      if (events.some((item) => item.seq === envelope.seq)) continue;
      needSort = true;
    }
    if (!cloned) {
      events = data.events.slice();
      cloned = true;
    }
    events.push(envelope);

    const event = envelope.event;
    if (event.type === "session_updated") {
      sessions = upsertSession(sessions, event.session);
    } else if (event.type === "queue_updated" && envelope.session_id) {
      queues = { ...queues, [envelope.session_id]: event.queue };
    } else if (event.type === "context_updated" && envelope.session_id) {
      sessions = sessions.map((session) =>
        session.id === envelope.session_id
          ? { ...session, context_used: event.used, context_limit: event.limit }
          : session,
      );
    } else if (event.type === "turn_finished" && envelope.session_id) {
      if (envelope.session_id !== activeId && !unread.includes(envelope.session_id)) {
        unread = [...unread, envelope.session_id];
      }
    } else if (event.type === "notice") {
      notice = event.body ? `${event.title}：${event.body}` : event.title;
    } else if (event.type === "approval_requested") {
      notice = `待审批：${event.request.tool_name}`;
    } else if (event.type === "question_requested") {
      notice = `待回答：${event.request.prompt}`;
    }
  }

  if (!cloned) return data;
  if (needSort) events.sort((left, right) => left.seq - right.seq);
  return { sessions, events, queues, unread, notice };
}

function upsertSession(list: Session[], session: Session): Session[] {
  const rest = list.filter((item) => item.id !== session.id);
  return [session, ...rest].sort((left, right) => right.updated_at - left.updated_at);
}
