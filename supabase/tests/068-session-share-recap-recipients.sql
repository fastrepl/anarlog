begin;
select plan(5);

select tests.create_supabase_user('recap_owner', 'recap-owner@example.com');
select tests.create_supabase_user('recap_admin', 'recap-admin@example.com');
select tests.create_supabase_user('recap_member', 'recap-member@example.com');
select tests.create_supabase_user('recap_granted', 'Recap-Granted@example.com');
select tests.create_supabase_user('recap_revoked', 'recap-revoked@example.com');
select tests.create_supabase_user('recap_team_peer', 'recap-team-peer@example.com');
select tests.create_supabase_user('recap_unconfirmed', 'recap-unconfirmed@example.com');

update auth.users
set email_confirmed_at = now()
where id in (
  tests.get_supabase_uid('recap_owner'),
  tests.get_supabase_uid('recap_admin'),
  tests.get_supabase_uid('recap_member'),
  tests.get_supabase_uid('recap_granted'),
  tests.get_supabase_uid('recap_revoked'),
  tests.get_supabase_uid('recap_team_peer')
);

create temporary table recap_recipients_state (
  name text primary key,
  id uuid not null default gen_random_uuid()
);
grant all on recap_recipients_state to anon, authenticated, service_role;
insert into recap_recipients_state (name)
values ('workspace'), ('team'), ('share');

select tests.authenticate_as_service_role();

insert into public.workspaces (id, owner_user_id, kind, name)
select id, tests.get_supabase_uid('recap_owner'), 'shared', name
from recap_recipients_state
where name in ('workspace', 'team');

insert into public.workspace_memberships (workspace_id, user_id, role)
select state.id, tests.get_supabase_uid(member.name), member.role
from recap_recipients_state as state
join (values
  ('workspace', 'recap_owner', 'owner'),
  ('workspace', 'recap_admin', 'admin'),
  ('workspace', 'recap_member', 'member'),
  ('workspace', 'recap_unconfirmed', 'admin'),
  ('team', 'recap_team_peer', 'member')
) as member (workspace, name, role)
  on member.workspace = state.name;

insert into public.session_shares (id, workspace_id, session_id, created_by_user_id)
select
  (select id from recap_recipients_state where name = 'share'),
  (select id from recap_recipients_state where name = 'workspace'),
  'recap-recipients-session',
  tests.get_supabase_uid('recap_owner');

insert into public.session_access_grants (share_id, grantee_user_id, revoked_at)
select state.id, tests.get_supabase_uid(grantee.name), grantee.revoked_at
from recap_recipients_state as state
cross join (values
  ('recap_granted', null::timestamptz),
  ('recap_revoked', now())
) as grantee (name, revoked_at)
where state.name = 'share';

insert into public.session_access_invitations (
  share_id, invitee_email, token_hash, created_at, expires_at, revoked_at
)
select state.id, invitation.email, extensions.digest(invitation.email, 'sha256'),
  invitation.expires_at - interval '14 days', invitation.expires_at,
  invitation.revoked_at
from recap_recipients_state as state
cross join (values
  ('pending@example.com', now() + interval '7 days', null::timestamptz),
  ('expired@example.com', now() - interval '1 day', null::timestamptz),
  ('revoked@example.com', now() + interval '7 days', now())
) as invitation (email, expires_at, revoked_at)
where state.name = 'share';

select tests.authenticate_as('recap_owner');

select results_eq(
  $$select email from public.list_session_share_recap_recipients(
    (select id from recap_recipients_state where name = 'share')
  ) order by email$$,
  $$values ('pending@example.com'), ('recap-admin@example.com'),
    ('recap-granted@example.com'), ('recap-owner@example.com')$$,
  'A restricted note lists grants, pending invitations and confirmed share managers'
);

select tests.authenticate_as_service_role();

update public.session_shares
set general_scope = 'workspace',
  general_workspace_id = (select id from recap_recipients_state where name = 'team')
where id = (select id from recap_recipients_state where name = 'share');

select tests.authenticate_as('recap_admin');

select results_eq(
  $$select email from public.list_session_share_recap_recipients(
    (select id from recap_recipients_state where name = 'share')
  ) order by email$$,
  $$values ('pending@example.com'), ('recap-admin@example.com'),
    ('recap-granted@example.com'), ('recap-owner@example.com'),
    ('recap-team-peer@example.com')$$,
  'A note shared with a workspace also lists that workspace''s members'
);

select tests.authenticate_as('recap_member');

select throws_ok(
  $$select * from public.list_session_share_recap_recipients(
    (select id from recap_recipients_state where name = 'share')
  )$$,
  '42501',
  'session access operation not permitted',
  'Only share managers can list recap recipients'
);

select tests.clear_authentication();

select throws_ok(
  $$select * from public.list_session_share_recap_recipients(
    (select id from recap_recipients_state where name = 'share')
  )$$,
  '42501',
  null,
  'Anonymous callers cannot list recap recipients'
);

reset role;

select ok(
  not has_function_privilege(
    'anon',
    'private.list_session_share_recap_recipients(uuid)',
    'execute'
  ),
  'Anonymous callers cannot run the private function'
);

select * from finish();
rollback;
