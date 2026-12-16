INSERT INTO
  calendars (id, name, enabled, provider, source, color)
VALUES
  (
    'studio',
    'Studio',
    1,
    'apple',
    'apple',
    '#6573db'
  );
INSERT INTO
  events (
    id,
    calendar_id,
    title,
    started_at,
    ended_at,
    provider
  )
VALUES
  (
    'review',
    'studio',
    'Cover design review',
    strftime(
      '%FT%TZ',
      'now',
      '+1 day',
      'start of day',
      '+10 hours'
    ),
    strftime(
      '%FT%TZ',
      'now',
      '+1 day',
      'start of day',
      '+11 hours'
    ),
    'apple'
  ),
  (
    'print',
    'studio',
    'Print studio visit',
    strftime(
      '%FT%TZ',
      'now',
      '+2 days',
      'start of day',
      '+14 hours'
    ),
    strftime(
      '%FT%TZ',
      'now',
      '+2 days',
      'start of day',
      '+15 hours'
    ),
    'apple'
  );
INSERT INTO
  folders (id, path, icon_json, instructions)
VALUES
  (
    'design',
    'Design',
    '{"type":"icon","value":"lightbulb","color":"#f2bd00"}',
    ''
  ),
  (
    'studio',
    'Studio',
    '{"type":"icon","value":"users","color":"#5b67d8"}',
    ''
  ),
  (
    'archive',
    'Archive',
    '{"type":"icon","value":"folder","color":"#31ad92"}',
    ''
  );
INSERT INTO
  sessions (
    id,
    title,
    created_at,
    started_at,
    ended_at,
    folder_path
  )
SELECT
  id,
  title,
  stamp,
  stamp,
  '',
  folder
FROM
  (
    SELECT
      'sketch' id,
      'Sketchbook tour' title,
      strftime(
        '%FT%TZ',
        'now',
        '-1 day',
        'start of day',
        '+16 hours'
      ) stamp,
      'Studio' folder
    UNION
    ALL
    SELECT
      'colors',
      'Choosing the cover colors',
      strftime(
        '%FT%TZ',
        'now',
        '-1 day',
        'start of day',
        '+14 hours'
      ),
      'Design'
    UNION
    ALL
    SELECT
      'type',
      'Type and layout',
      strftime(
        '%FT%TZ',
        'now',
        '-1 day',
        'start of day',
        '+10 hours'
      ),
      'Design'
  );
INSERT INTO
  humans (id, owner_user_id, name, email, created_at)
VALUES
  (
    'pip',
    '00000000-0000-0000-0000-000000000000',
    'Pip Example',
    'pip@example.com',
    '2026-01-01T00:00:00Z'
  );
INSERT INTO
  session_participants (
    id,
    session_id,
    human_id,
    display_name,
    email,
    source
  )
SELECT
  id || '-pip',
  id,
  'pip',
  'Pip Example',
  'pip@example.com',
  'manual'
FROM
  sessions
WHERE
  id IN ('colors', 'type');
