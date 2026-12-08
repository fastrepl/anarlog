begin;
select plan(35);

select tests.create_supabase_user('domain_owner', 'owner@acme.test');
select tests.create_supabase_user('domain_rival', 'owner@rival.test');
select tests.create_supabase_user('domain_early', 'early@acme.test');
select tests.create_supabase_user('domain_outsider', 'outsider@elsewhere.test');
select tests.create_supabase_user('domain_contractor', 'contractor@elsewhere.test');
select tests.create_supabase_user('domain_legacy_member', 'member@legacy.test');
select tests.create_supabase_user('domain_legacy_stranger', 'stranger@legacy.test');

create temporary table domain_test_state (
  name text primary key,
  workspace_id uuid,
  token text
);

grant all on domain_test_state to authenticated, service_role;

create function pg_temp.google_session(p_email text)
returns jsonb
language sql
as $$
  select jsonb_build_object(
    'user_id', (select id::text from auth.users where email = p_email),
    'claims', jsonb_build_object(
      'email', p_email,
      'app_metadata', jsonb_build_object(
        'provider', 'google',
        'providers', jsonb_build_array('google')
      )
    )
  )
$$;

grant execute on function pg_temp.google_session(text) to authenticated, service_role;

reset role;

update auth.users
set email_confirmed_at = now()
where email in (
  'owner@acme.test',
  'owner@rival.test',
  'early@acme.test',
  'outsider@elsewhere.test',
  'contractor@elsewhere.test'
);

select tests.authenticate_as_hyprnote_pro('domain_owner');

insert into domain_test_state (name, workspace_id)
select 'acme', workspace_id from public.create_workspace('Acme');
insert into domain_test_state (name, workspace_id)
select 'legacy', workspace_id from public.create_workspace('Legacy');

select tests.clear_authentication();
reset role;

select tests.enable_workspace_plan(
  (select workspace_id from domain_test_state where name = 'acme'),
  'enterprise'
);
select tests.enable_workspace_plan(
  (select workspace_id from domain_test_state where name = 'legacy'),
  'enterprise'
);

select tests.authenticate_as_hyprnote_pro('domain_owner');

select throws_ok(
  $$
    select * from public.claim_workspace_domain(
      (select workspace_id from domain_test_state where name = 'acme'),
      'gmail.com'
    )
  $$,
  '22023',
  'public email domains cannot be claimed',
  'Public email domains cannot be claimed'
);

select throws_ok(
  $$
    select * from public.claim_workspace_domain(
      (select workspace_id from domain_test_state where name = 'acme'),
      'eu.gmail.com'
    )
  $$,
  '22023',
  'public email domains cannot be claimed',
  'Subdomains of public email domains cannot be claimed'
);

update domain_test_state
set token = claimed.verification_token
from public.claim_workspace_domain(
  (select workspace_id from domain_test_state where name = 'acme'),
  'acme.test'
) as claimed
where name = 'acme';

select results_eq(
  $$
    select status, length(verification_token)
    from public.claim_workspace_domain(
      (select workspace_id from domain_test_state where name = 'acme'),
      'Acme.Test '
    )
  $$,
  $$values ('unverified'::text, 32)$$,
  'A new claim stays unverified and carries a DNS verification token'
);

select throws_ok(
  $$
    select * from public.set_workspace_policy(
      (select workspace_id from domain_test_state where name = 'acme'),
      array['restricted', 'workspace']::text[],
      'restricted',
      null,
      true,
      true,
      true
    )
  $$,
  '22023',
  'verify an email domain before requiring SSO',
  'Require SSO cannot be enabled on an unverified domain'
);

select throws_ok(
  $$
    select * from public.mark_workspace_domain_verified(
      (select workspace_id from domain_test_state where name = 'acme'),
      'acme.test',
      (select token from domain_test_state where name = 'acme')
    )
  $$,
  '42501',
  null,
  'Workspace admins cannot mark their own domain verified'
);

select tests.clear_authentication();
reset role;

insert into public.workspace_policies (workspace_id, require_sso)
select workspace_id, true from domain_test_state where name in ('acme', 'legacy');

select tests.create_supabase_user('domain_signup_unverified', 'signup@acme.test');
update auth.users
set email_confirmed_at = now()
where id = tests.get_supabase_uid('domain_signup_unverified');

select is(
  (
    select count(*)
    from public.workspace_memberships
    where workspace_id = (select workspace_id from domain_test_state where name = 'acme')
      and user_id = tests.get_supabase_uid('domain_signup_unverified')
  ),
  0::bigint,
  'An unverified claim does not enroll new sign-ups'
);

select is(
  public.email_requires_sso('early@acme.test'),
  false,
  'An unverified claim does not require SSO'
);

select lives_ok(
  $$ select public.custom_access_token_hook(pg_temp.google_session('early@acme.test')) $$,
  'An unverified claim does not block sign-in on the domain'
);

select tests.authenticate_as_service_role();

select throws_ok(
  $$
    select * from public.mark_workspace_domain_verified(
      (select workspace_id from domain_test_state where name = 'acme'),
      'acme.test',
      'not-the-claim-token'
    )
  $$,
  'P0002',
  'domain claim not found',
  'Verification needs the claim token'
);

select results_eq(
  $$
    select status
    from public.mark_workspace_domain_verified(
      (select workspace_id from domain_test_state where name = 'acme'),
      'acme.test',
      (select token from domain_test_state where name = 'acme')
    )
  $$,
  $$values ('verified'::text)$$,
  'The API marks a claim verified once its TXT record is found'
);

select tests.clear_authentication();
reset role;

select is(
  public.email_requires_sso('early@acme.test'),
  true,
  'A verified domain with Require SSO requires SSO'
);

select throws_ok(
  $$ select public.custom_access_token_hook(pg_temp.google_session('early@acme.test')) $$,
  '42501',
  'this organization requires SSO',
  'A verified domain with Require SSO blocks non-SSO sign-in'
);

select tests.authenticate_as_hyprnote_pro('domain_owner');
select * from public.create_workspace_invitation(
  (select workspace_id from domain_test_state where name = 'acme'),
  'late@acme.test'
);
select tests.clear_authentication();
reset role;

select tests.create_supabase_user('domain_signup_verified', 'late@acme.test');

select is(
  (
    select count(*)
    from public.workspace_memberships
    where workspace_id = (select workspace_id from domain_test_state where name = 'acme')
      and user_id = tests.get_supabase_uid('domain_signup_verified')
  ),
  0::bigint,
  'A verified domain does not enroll a sign-up before its email is confirmed'
);

update auth.users
set email_confirmed_at = now()
where id = tests.get_supabase_uid('domain_signup_verified');

select is(
  (
    select count(*)
    from public.workspace_memberships
    where workspace_id = (select workspace_id from domain_test_state where name = 'acme')
      and user_id = tests.get_supabase_uid('domain_signup_verified')
      and deleted_at is null
  ),
  1::bigint,
  'A verified domain enrolls new sign-ups once their email is confirmed'
);

select ok(
  (
    select accepted_at is not null
      and invitee_user_id = tests.get_supabase_uid('domain_signup_verified')
    from public.workspace_invitations
    where workspace_id = (select workspace_id from domain_test_state where name = 'acme')
      and invitee_email = 'late@acme.test'
  ),
  'Domain enrollment accepts the sign-up''s pending invitation'
);

select tests.create_supabase_user('domain_guest', 'guest@acme.test');
update auth.users
set is_anonymous = true, email_confirmed_at = now()
where id = tests.get_supabase_uid('domain_guest');

select is(
  (
    select count(*)
    from public.workspace_memberships
    where workspace_id = (select workspace_id from domain_test_state where name = 'acme')
      and user_id = tests.get_supabase_uid('domain_guest')
  ),
  0::bigint,
  'A verified domain does not enroll anonymous accounts'
);

-- Claims that predate verification are grandfathered as pending_review.
insert into public.workspace_verified_domains (workspace_id, domain, status)
select workspace_id, 'legacy.test', 'pending_review'
from domain_test_state
where name = 'legacy';

insert into public.workspace_memberships (workspace_id, user_id, role)
select workspace_id, tests.get_supabase_uid('domain_legacy_member'), 'member'
from domain_test_state
where name = 'legacy';

select throws_ok(
  $$ select public.custom_access_token_hook(pg_temp.google_session('member@legacy.test')) $$,
  '42501',
  'this organization requires SSO',
  'A claim pending review still requires SSO for the workspace members'
);

select lives_ok(
  $$ select public.custom_access_token_hook(pg_temp.google_session('stranger@legacy.test')) $$,
  'A claim pending review does not block other accounts on the domain'
);

select is(
  public.email_requires_sso('stranger@legacy.test'),
  false,
  'A claim pending review does not report SSO as required for the domain'
);

select tests.create_supabase_user('domain_signup_legacy', 'signup@legacy.test');
update auth.users
set email_confirmed_at = now()
where id = tests.get_supabase_uid('domain_signup_legacy');

select is(
  (
    select count(*)
    from public.workspace_memberships
    where user_id = tests.get_supabase_uid('domain_signup_legacy')
      and workspace_id = (select workspace_id from domain_test_state where name = 'legacy')
  ),
  0::bigint,
  'A claim pending review does not enroll new sign-ups'
);

select tests.authenticate_as_hyprnote_pro('domain_rival');

insert into domain_test_state (name, workspace_id)
select 'rival', workspace_id from public.create_workspace('Rival');

select tests.clear_authentication();
reset role;

select tests.enable_workspace_plan(
  (select workspace_id from domain_test_state where name = 'rival'),
  'enterprise'
);

select tests.authenticate_as_hyprnote_pro('domain_rival');

select throws_ok(
  $$
    select * from public.claim_workspace_domain(
      (select workspace_id from domain_test_state where name = 'rival'),
      'acme.test'
    )
  $$,
  '23505',
  'email domain is already used by another workspace',
  'A domain another workspace verified cannot be claimed'
);

update domain_test_state
set token = claimed.verification_token
from public.claim_workspace_domain(
  (select workspace_id from domain_test_state where name = 'rival'),
  'legacy.test'
) as claimed
where name = 'rival';

select tests.clear_authentication();
select tests.authenticate_as_service_role();

select results_eq(
  $$
    select status
    from public.mark_workspace_domain_verified(
      (select workspace_id from domain_test_state where name = 'rival'),
      'legacy.test',
      (select token from domain_test_state where name = 'rival')
    )
  $$,
  $$values ('verified'::text)$$,
  'Another workspace can prove ownership of a domain pending review'
);

select results_eq(
  $$
    select claimed.workspace_id, claimed.status
    from public.workspace_verified_domains as claimed
    where claimed.domain = 'legacy.test'
  $$,
  $$
    select workspace_id, 'verified'::text
    from domain_test_state
    where name = 'rival'
  $$,
  'Proven ownership replaces the unproven claim'
);

select throws_ok(
  $$
    select * from public.mark_workspace_domain_verified(
      (select workspace_id from domain_test_state where name = 'legacy'),
      'legacy.test',
      'token-of-the-replaced-claim'
    )
  $$,
  '23505',
  'email domain is already used by another workspace',
  'Verifying a replaced claim reports the other workspace''s ownership'
);

select tests.clear_authentication();
select tests.authenticate_as_hyprnote_pro('domain_owner');

select lives_ok(
  $$
    select * from public.set_workspace_policy(
      (select workspace_id from domain_test_state where name = 'legacy'),
      array['restricted', 'workspace']::text[],
      'restricted',
      null,
      true,
      true,
      true
    )
  $$,
  'Policy edits keep working after the workspace loses its domain claim'
);

select tests.clear_authentication();
reset role;

-- SCIM tokens only reach the workspace's own directory.
insert into public.workspace_memberships (workspace_id, user_id, role)
select workspace_id, tests.get_supabase_uid('domain_contractor'), 'member'
from domain_test_state
where name = 'acme';

insert into public.sync_devices (user_id, device_fingerprint)
values
  (tests.get_supabase_uid('domain_outsider'), 'fp-outsider-0001'),
  (tests.get_supabase_uid('domain_contractor'), 'fp-contractor-0001'),
  (tests.get_supabase_uid('domain_signup_verified'), 'fp-late-0001');

select tests.authenticate_as_hyprnote_pro('domain_owner');

select public.rotate_workspace_scim_token(
  (select workspace_id from domain_test_state where name = 'acme'),
  'acme.test',
  'scim-token-acme-0123456789abcdef0123456789'
);

select tests.clear_authentication();
select tests.authenticate_as_service_role();

select throws_ok(
  $$
    select * from public.scim_apply_user(
      'scim-token-acme-0123456789abcdef0123456789',
      'outsider@elsewhere.test',
      true
    )
  $$,
  'P0002',
  'scim user not found',
  'SCIM cannot provision an account outside the directory'
);

select throws_ok(
  $$
    select * from public.scim_apply_user(
      'scim-token-acme-0123456789abcdef0123456789',
      'nobody@elsewhere.test',
      true
    )
  $$,
  'P0002',
  'scim user not found',
  'Unknown accounts get the same SCIM answer as out-of-scope ones'
);

select tests.clear_authentication();
reset role;
select tests.create_supabase_user('domain_unconfirmed', 'pending@acme.test');
select tests.authenticate_as_service_role();

select throws_ok(
  $$
    select * from public.scim_apply_user(
      'scim-token-acme-0123456789abcdef0123456789',
      'pending@acme.test',
      true
    )
  $$,
  'P0002',
  'scim user not found',
  'SCIM cannot provision an account whose email is unconfirmed'
);

select throws_ok(
  $$
    select * from public.scim_apply_user(
      'scim-token-acme-0123456789abcdef0123456789',
      'guest@acme.test',
      true
    )
  $$,
  'P0002',
  'scim user not found',
  'SCIM cannot provision an anonymous account'
);

select throws_ok(
  $$
    select * from public.scim_apply_user_id(
      'scim-token-acme-0123456789abcdef0123456789',
      tests.get_supabase_uid('domain_outsider'),
      false
    )
  $$,
  'P0002',
  'scim user not found',
  'SCIM cannot deprovision an account outside the directory by id'
);

select throws_ok(
  $$
    select * from public.scim_apply_user_id(
      'scim-token-wrong-0123456789abcdef0123456789',
      tests.get_supabase_uid('domain_outsider'),
      false
    )
  $$,
  '42501',
  'invalid scim token',
  'An invalid SCIM token is rejected for an existing account id'
);

select throws_ok(
  $$
    select * from public.scim_apply_user_id(
      'scim-token-wrong-0123456789abcdef0123456789',
      '00000000-0000-4000-8000-00000000dead',
      false
    )
  $$,
  '42501',
  'invalid scim token',
  'An invalid SCIM token is rejected the same way for an unknown id'
);

select lives_ok(
  $$
    select * from public.scim_apply_user(
      'scim-token-acme-0123456789abcdef0123456789',
      'early@acme.test',
      true
    )
  $$,
  'SCIM can provision an account on a verified domain'
);

select lives_ok(
  $$
    select * from public.scim_apply_user(
      'scim-token-acme-0123456789abcdef0123456789',
      'contractor@elsewhere.test',
      false
    );
    select * from public.scim_apply_user(
      'scim-token-acme-0123456789abcdef0123456789',
      'late@acme.test',
      false
    )
  $$,
  'SCIM can deprovision members of its workspace'
);

select tests.clear_authentication();
reset role;

select results_eq(
  $$
    select
      users.email::text,
      exists (
        select 1
        from public.workspace_memberships as membership
        where membership.workspace_id = (select workspace_id from domain_test_state where name = 'acme')
          and membership.user_id = users.id
          and membership.deleted_at is null
      ),
      (select count(*) from public.sync_devices as device where device.user_id = users.id)
    from auth.users as users
    where users.email in (
      'outsider@elsewhere.test',
      'contractor@elsewhere.test',
      'late@acme.test',
      'early@acme.test'
    )
    order by users.email
  $$,
  $$
    values
      ('contractor@elsewhere.test'::text, false, 1::bigint),
      ('early@acme.test'::text, true, 0::bigint),
      ('late@acme.test'::text, false, 0::bigint),
      ('outsider@elsewhere.test'::text, false, 1::bigint)
  $$,
  'SCIM leaves outsiders alone and signs out only accounts on the workspace domain'
);

select * from finish();
rollback;
