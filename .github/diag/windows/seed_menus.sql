-- An event two and a half hours from now, so Home's Upcoming lists it with its Delete Event
-- menu. The fixture's own Design review has no tracking id and so no menu.
INSERT INTO session_documents (id, session_id, kind, title, body_format, body, sort_order)
VALUES ('summary-standup', 's-standup', 'summary', 'Agenda', 'prosemirror_json', '{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Review checklist"}]}]}', 1);

INSERT INTO
  events (id, tracking_id_event, calendar_id, title, started_at, ended_at, provider)
VALUES
  (
    'evt-diag-review',
    'diag-review',
    'cal-work',
    'Roadmap review',
    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+150 minutes'),
    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+210 minutes'),
    'apple'
  );
