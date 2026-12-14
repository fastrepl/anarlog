-- An event two hours from now, so Home's Upcoming lists it with its Delete Event menu.
INSERT INTO
  events (id, tracking_id_event, calendar_id, title, started_at, ended_at, provider)
VALUES
  (
    'evt-diag-review',
    'diag-review',
    'cal-work',
    'Design review',
    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+2 hours'),
    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+3 hours'),
    'apple'
  );
