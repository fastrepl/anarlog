import { Directory, File, Paths } from "expo-file-system";
import { wavHeader } from "@/audio/pcm-wav";
import { createSession } from "@/data/session";
import { execute, executeTransaction } from "@/db";
import { id, nowIso } from "@/lib/ids";

const NOTE_ID = "00000000-0000-4000-8000-00000000a130";
const TITLE = "Quarterly planning sync";

const SUMMARY = `# Summary

## Decisions
- Ship the offline export before the March review.
- Keep the onboarding checklist to three steps.
- Move the analytics dashboard to the next quarter.

## Roadmap
- Week 1: finish the import flow and its error states.
- Week 2: polish search on mobile and add filters.
- Week 3: beta for the shared folders, invite five teams.
- Week 4: write the migration guide and record a demo.

## Risks
- The sync backlog grows when large folders move at once.
- Two vendors still owe us their security questionnaires.
- Hiring for the platform role is slower than planned.

## Action items
- Alex drafts the export spec by Friday.
- Sam reviews the folder permission model.
- Robin books the customer interviews for next week.
- Jordan updates the pricing page copy.
- Casey checks the crash reports from the last build.

## Notes
- Customers ask for calendar based reminders more than any other feature.
- Support tickets dropped by a fifth after the last release.
- The team wants one shared demo workspace with fake data.
- Next sync is in two weeks, same time.`;

const MEMO = `Agenda
1. Review last quarter
2. Roadmap for the next twelve weeks
3. Risks and owners

Bring the export numbers and the support ticket trend.
Ask about the folder permission edge cases.
Follow up on the security questionnaires.
Check if the demo workspace can be reset nightly.`;

const TURNS = [
  "Okay, let's get started. Thanks everyone for joining the quarterly planning sync.",
  "Happy to be here. I put the export numbers in the doc before the call.",
  "Great. First item is the offline export. Where are we with it?",
  "The import flow is nearly done. We still need the error states and a retry.",
  "Can we ship the export before the March review, or is that too tight?",
  "It is tight but doable if we cut the advanced filters for now.",
  "Let's do that. Filters can follow in the next release.",
  "On search, mobile still feels slow on large libraries.",
  "We can add an index and limit the first page to fifty results.",
  "Sounds good. What about the shared folders beta?",
  "We have five teams ready to try it. I will send invites on Monday.",
  "Any risks we should flag for the review?",
  "The sync backlog grows when large folders move at once. We are watching it.",
  "And two vendors still owe us their security questionnaires.",
  "I will chase both of them this week.",
  "Hiring for the platform role is slower than we planned.",
  "Let's widen the search and ask the team for referrals.",
  "Last thing: customers keep asking for calendar reminders.",
  "That is the most requested feature this quarter, by a wide margin.",
  "Let's scope it in the next sync. Same time in two weeks?",
  "Works for me. I will send the notes after the call.",
];

const OTHER_NOTES = [
  "Design review: onboarding",
  "Customer interview, logistics team",
  "Weekly engineering standup",
  "Hiring loop debrief",
  "Pricing page workshop",
  "Support ticket triage",
  "Security questionnaire walkthrough",
  "Launch checklist",
  "Retro: last release",
];

const SUMMARY_INSERT_SQL = `
INSERT INTO session_documents (
  id, workspace_id, session_id, kind, title, body_format, body, created_by,
  updated_by, created_at, updated_at, deleted_at
)
SELECT ?, workspace_id, id, 'summary', 'Summary', 'markdown', ?,
  owner_user_id, owner_user_id, ?, ?, NULL
FROM sessions
WHERE id = ? AND deleted_at IS NULL
`;

const TRANSCRIPT_INSERT_SQL = `
INSERT INTO transcripts (
  id, workspace_id, owner_user_id, session_id, source, provider,
  model, language, started_at_ms, ended_at_ms, audio_attachment_id,
  memo, words_json, speaker_hints_json, metadata_json, created_at,
  updated_at, deleted_at
)
SELECT ?, session.workspace_id, session.owner_user_id, session.id,
  'batch_transcription', 'deepgram', 'nova-3', 'en', 0, NULL, '', '',
  ?, '[]', '{}', ?, ?, NULL
FROM sessions AS session
WHERE session.id = ? AND session.deleted_at IS NULL
`;

const NOTE_BODY_SQL = `UPDATE session_documents SET body = ?, body_format = 'markdown', updated_at = ? WHERE id = ? AND kind = 'note'`;

function words() {
  let at = 0;
  return TURNS.flatMap((turn, index) =>
    turn.split(" ").map((text) => {
      const start = at;
      at += 350;
      return { id: id(), text, start_ms: start, end_ms: at, channel: index % 2 };
    }),
  );
}

async function attach(session: string, seconds: number) {
  const dir = new Directory(Paths.document, "sessions", session);
  dir.create({intermediates: true, idempotent:true});
  const file = new File(dir, "sample.wav");
  const pcm = new Uint8Array(44 + 32000 * seconds);
  pcm.set(wavHeader(pcm.length - 44, 16000, 1));
  file.create({overwrite:true});
  file.write(pcm);
  const key = `session-audio:${session}`;
  const t = nowIso();
  await executeTransaction([
    {sql:`INSERT INTO session_attachments (id, workspace_id, session_id, filename, relative_path, content_type, size_bytes, sha256, storage_kind, cloud_object_key, source_type, source_id, metadata_json, cloud_sync_enabled, created_at, updated_at, deleted_at)
      SELECT ?, workspace_id, id, 'sample.wav', 'sample.wav', 'audio/wav', ?, ?, 'local_file', '', 'session_audio', 'primary', '{"transcript_status":"complete"}', 0, ?, ?, NULL FROM sessions WHERE id = ?`,params:[key,pcm.length,"a".repeat(64),t,t,session]},
    {sql:`INSERT INTO attachment_local_state (attachment_id, session_id, relative_path, availability, updated_at) VALUES (?, ?, 'sample.wav', 'present', ?)`,params:[key,session,t]},
  ]);
}

export async function seedDiagNotes() {
  const existing = await execute<{ id: string }>(
    "SELECT id FROM sessions WHERE id = ?",
    [NOTE_ID],
  );
  if (existing.length > 0) return;
  await createSession({ sessionId: NOTE_ID, title: TITLE, trackCreated: false });
  const now = nowIso();
  await executeTransaction([
    { sql: NOTE_BODY_SQL, params: [`# ${TITLE}\n\n${MEMO}`, now, NOTE_ID] },
    { sql: SUMMARY_INSERT_SQL, params: [id(), SUMMARY, now, now, NOTE_ID] },
    {
      sql: TRANSCRIPT_INSERT_SQL,
      params: [id(), JSON.stringify(words()), now, now, NOTE_ID],
    },
  ]);
  await attach(NOTE_ID,120);
  const day = 24 * 60 * 60 * 1000;
  for (const [index, title] of OTHER_NOTES.entries()) {
    const sessionId = await createSession({
      title,
      createdAt: new Date(Date.now() - (index + 1) * day).toISOString(),
      trackCreated: false,
    });
    await execute(NOTE_BODY_SQL, [
      `# ${title}\n\nNotes from ${title.toLowerCase()}.`,
      nowIso(),
      sessionId,
    ]);
    if (index === 0) await attach(sessionId, 10);
    if (index===1 || index===2) {
      await executeTransaction([
        { sql: SUMMARY_INSERT_SQL, params: [id(), SUMMARY, now, now, sessionId] },
        { sql: TRANSCRIPT_INSERT_SQL, params: [id(), JSON.stringify(words()), now, now, sessionId] }
      ]);
      if (index===2) await attach(sessionId,4);
    }
  }
}
