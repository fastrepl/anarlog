begin;
select no_plan();

select tests.create_supabase_user('join_owner', 'owner@Auto-Join-Company.test');
select tests.create_supabase_user('join_existing', 'existing@auto-join-company.test');
select tests.create_supabase_user('join_unverified', 'unverified@auto-join-company.test');
select tests.create_supabase_user('join_full', 'full@auto-join-company.test');
select tests.create_supabase_user('join_invited', 'invited@auto-join-company.test');
select tests.create_supabase_user('join_outside', 'outside@other-company.test');
select tests.create_supabase_user('join_subdomain', 'person@sub.auto-join-company.test');
select tests.create_supabase_user('join_lookalike', 'person@auto-join-company.test.evil.test');
select tests.create_supabase_user('join_later', 'later@auto-join-company.test');

update auth.users set email_confirmed_at = now()
where id in (
  tests.get_supabase_uid('join_owner'), tests.get_supabase_uid('join_existing'),
  tests.get_supabase_uid('join_full'), tests.get_supabase_uid('join_invited'),
  tests.get_supabase_uid('join_outside'), tests.get_supabase_uid('join_subdomain'),
  tests.get_supabase_uid('join_lookalike'), tests.get_supabase_uid('join_later')
);
update auth.users set email_confirmed_at = null
where id = tests.get_supabase_uid('join_unverified');

create temporary table email_join_state (name text primary key, workspace_id uuid);
grant all on email_join_state to authenticated, service_role;
select tests.authenticate_as('join_owner');
insert into email_join_state
select 'main', workspace_id from public.create_workspace('Email join team');
select results_eq(
  $$ select domain, enabled from public.get_workspace_email_auto_join((select workspace_id from email_join_state where name = 'main')) $$,
  $$ values ('auto-join-company.test'::text, false) $$,
  'Auto-join is off by default and uses the verified owner email domain'
);
select throws_ok(
  $$ select public.set_workspace_email_auto_join((select workspace_id from email_join_state where name = 'main'), true) $$,
  '42501', 'workspace capability required: team.manage_members',
  'An unpaid workspace cannot enable team auto-join'
);
reset role;
select tests.enable_workspace_plan((select workspace_id from email_join_state where name = 'main'), 'team', 3);
select tests.authenticate_as('join_owner');
select results_eq(
  $$ select domain, status from public.claim_workspace_domain((select workspace_id from email_join_state where name = 'main'), 'auto-join-company.test') $$,
  $$ values ('auto-join-company.test'::text, 'unverified'::text) $$,
  'The owner of a Team workspace can claim the company email domain'
);
select lives_ok(
  $$ select public.set_workspace_email_auto_join((select workspace_id from email_join_state where name = 'main'), true) $$,
  'The owner can turn on auto-join before any domain is verified'
);
reset role;
select tests.create_supabase_user('join_early', 'early@auto-join-company.test');
update auth.users set email_confirmed_at = now(), last_sign_in_at = now() where id = tests.get_supabase_uid('join_early');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_early')), 0::bigint, 'Auto-join adds nobody until the workspace proves it owns the domain');
select tests.authenticate_as('join_owner');
select public.set_workspace_email_auto_join((select workspace_id from email_join_state where name = 'main'), false);
select results_eq(
  $$ select domain, enabled, verified from public.get_workspace_email_auto_join((select workspace_id from email_join_state where name = 'main')) $$,
  $$ values ('auto-join-company.test'::text, false, false) $$,
  'The owner sees that the domain is not verified yet'
);
reset role;
select tests.authenticate_as_service_role();
select results_eq(
  $$
    select status from public.mark_workspace_domain_verified(
      (select workspace_id from email_join_state where name = 'main'),
      'auto-join-company.test',
      (select verification_token from public.workspace_verified_domains where workspace_id = (select workspace_id from email_join_state where name = 'main'))
    )
  $$,
  $$ values ('verified'::text) $$,
  'A Team workspace verifies its domain once the TXT record is found'
);
select tests.clear_authentication();
reset role;
select tests.authenticate_as('join_owner');
select results_eq(
  $$ select enabled, verified from public.get_workspace_email_auto_join((select workspace_id from email_join_state where name = 'main')) $$,
  $$ values (false, true) $$,
  'The owner sees that the domain is verified before auto-join is on'
);
reset role;

-- A verified domain on Team only powers auto-join: capture, Require SSO and SCIM stay Enterprise-only.
select tests.create_supabase_user('join_captured', 'captured@auto-join-company.test');
update auth.users set email_confirmed_at = now() where id = tests.get_supabase_uid('join_captured');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_captured')), 0::bigint, 'A Team workspace''s verified domain does not enroll sign-ups by itself');
insert into public.workspace_policies (workspace_id, require_sso)
select workspace_id, true from email_join_state where name = 'main'
on conflict (workspace_id) do update set require_sso = true;
select is(public.email_requires_sso('captured@auto-join-company.test'), false, 'Require SSO does not apply to a Team workspace''s verified domain');
update public.workspace_policies set require_sso = false where workspace_id = (select workspace_id from email_join_state where name = 'main');
select tests.authenticate_as('join_owner');
select throws_ok(
  $$ select * from public.set_workspace_policy((select workspace_id from email_join_state where name = 'main'), array['restricted', 'workspace']::text[], 'restricted', null, true, true, true) $$,
  '42501', 'workspace capability required: team.manage_policies',
  'A Team workspace cannot turn on Require SSO'
);
select throws_ok(
  $$ select public.rotate_workspace_scim_token((select workspace_id from email_join_state where name = 'main'), 'auto-join-company.test', 'scim-token-team-0123456789abcdef0123456789') $$,
  '42501', 'workspace capability required: enterprise.scim',
  'A Team workspace cannot install a SCIM token'
);
reset role;
insert into public.workspace_identity_providers (workspace_id, domain, scim_token_hash)
select workspace_id, 'auto-join-company.test', extensions.digest('scim-token-team-0123456789abcdef0123456789', 'sha256')
from email_join_state where name = 'main';
select tests.authenticate_as_service_role();
select throws_ok(
  $$ select * from public.scim_apply_user('scim-token-team-0123456789abcdef0123456789', 'captured@auto-join-company.test', true) $$,
  '42501', 'invalid scim token',
  'SCIM does not act for a Team workspace with a verified domain'
);
select tests.clear_authentication();
reset role;

select tests.authenticate_as('join_owner');
select lives_ok(
  $$ select public.set_workspace_email_auto_join((select workspace_id from email_join_state where name = 'main'), true) $$,
  'The owner of a Team workspace can enable auto-join on a verified domain without Enterprise'
);
select lives_ok(
  $$ select public.set_workspace_email_auto_join((select workspace_id from email_join_state where name = 'main'), true) $$,
  'Enabling auto-join twice is idempotent'
);
reset role;

select ok(not has_table_privilege('authenticated', 'public.workspace_email_auto_join', 'INSERT'), 'Clients cannot insert arbitrary domains');
select ok(not has_function_privilege('anon', 'public.set_workspace_email_auto_join(uuid,boolean)', 'EXECUTE'), 'Anonymous callers cannot change auto-join');
select ok(not has_function_privilege('authenticated', 'private.email_auto_join_domain(uuid)', 'EXECUTE'), 'Clients cannot inspect other users email domains');

update auth.users set last_sign_in_at = now() where id = tests.get_supabase_uid('join_existing');
select results_eq(
  $$ select role from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_existing') $$,
  array['member'::text], 'An existing verified account joins as a member on sign-in'
);
update auth.users set last_sign_in_at = now() where id = tests.get_supabase_uid('join_unverified');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_unverified')), 0::bigint, 'An unverified account cannot join');
update auth.users set email_confirmed_at = now() where id = tests.get_supabase_uid('join_unverified');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_unverified')), 1::bigint, 'Confirming email completes automatic joining');
select lives_ok(
  $$ update auth.users set last_sign_in_at = now() where id = tests.get_supabase_uid('join_full') $$,
  'A full team never blocks sign-in'
);
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_full')), 1::bigint, 'Automatic joining can exceed the previously purchased quantity');
update public.workspaces set seat_limit = 4 where id = (select workspace_id from email_join_state where name = 'main');
update auth.users set last_sign_in_at = now() where id = tests.get_supabase_uid('join_full');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_full')), 1::bigint, 'Repeated sign-in does not create a duplicate membership');

update public.workspaces set seat_limit = 5 where id = (select workspace_id from email_join_state where name = 'main');
select tests.authenticate_as('join_owner');
select * from public.create_workspace_invitation((select workspace_id from email_join_state where name = 'main'), 'invited@auto-join-company.test');
reset role;
select lives_ok(
  $$ update auth.users set last_sign_in_at = now() where id = tests.get_supabase_uid('join_invited') $$,
  'A pending invitation is accepted during automatic joining'
);
select is((select used_seats from private.workspace_seat_usage((select workspace_id from email_join_state where name = 'main'))), 5, 'An invited auto-joiner takes exactly one seat');
select ok((select accepted_at is not null from public.workspace_invitations where workspace_id = (select workspace_id from email_join_state where name = 'main') and invitee_email = 'invited@auto-join-company.test'), 'The pending invitation is marked accepted');

update public.workspaces set seat_limit = 20 where id = (select workspace_id from email_join_state where name = 'main');
update auth.users set last_sign_in_at = now() where id in (tests.get_supabase_uid('join_outside'), tests.get_supabase_uid('join_subdomain'), tests.get_supabase_uid('join_lookalike'));
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id in (tests.get_supabase_uid('join_outside'), tests.get_supabase_uid('join_subdomain'), tests.get_supabase_uid('join_lookalike'))), 0::bigint, 'Only the exact company domain matches');

update public.workspace_memberships set role = 'admin' where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_existing');
select tests.authenticate_as('join_existing');
select throws_ok(
  $$ select public.set_workspace_email_auto_join((select workspace_id from email_join_state where name = 'main'), false) $$,
  '42501', 'only the workspace owner can configure email auto-join', 'An admin cannot change the owner setting'
);
select throws_ok(
  $$ select * from public.get_workspace_email_auto_join((select workspace_id from email_join_state where name = 'main')) $$,
  '42501', 'only the workspace owner can configure email auto-join', 'An admin cannot read the owner setting'
);
reset role;
update auth.users set last_sign_in_at = now() where id = tests.get_supabase_uid('join_existing');
select is((select role from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_existing')), 'admin', 'Repeated sign-in preserves existing roles');
update public.workspace_memberships set deleted_at = now() where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_existing');
update auth.users set last_sign_in_at = now() where id = tests.get_supabase_uid('join_existing');
select ok((select deleted_at is not null from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_existing')), 'Removed members are not automatically reinstated');

select tests.authenticate_as('join_owner');
insert into email_join_state select 'duplicate', workspace_id from public.create_workspace('Second team');
reset role;
select tests.enable_workspace_plan((select workspace_id from email_join_state where name = 'duplicate'));
select tests.authenticate_as('join_owner');
select throws_ok(
  $$ select * from public.claim_workspace_domain((select workspace_id from email_join_state where name = 'duplicate'), 'auto-join-company.test') $$,
  '23505', 'email domain is already used by another workspace',
  'Another workspace cannot claim a domain this team verified'
);
select lives_ok(
  $$ select public.set_workspace_email_auto_join((select workspace_id from email_join_state where name = 'duplicate'), true) $$,
  'Another workspace can turn on auto-join without a verified domain to join on'
);
select public.set_workspace_email_auto_join((select workspace_id from email_join_state where name = 'main'), false);
reset role;
update auth.users set last_sign_in_at = now() where id = tests.get_supabase_uid('join_later');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_later')), 0::bigint, 'Disabling stops future automatic joins');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and deleted_at is null), 4::bigint, 'Disabling preserves existing members');

select tests.authenticate_as('join_owner');
select public.set_workspace_email_auto_join((select workspace_id from email_join_state where name = 'main'), true);
reset role;
update auth.users set is_anonymous = true where id = tests.get_supabase_uid('join_later');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_later')), 0::bigint, 'Anonymous accounts cannot join even with a confirmed-looking email');
update auth.users set is_anonymous = false where id = tests.get_supabase_uid('join_later');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_later')), 1::bigint, 'A converted verified account can join');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'duplicate') and user_id = tests.get_supabase_uid('join_later')), 0::bigint, 'One company domain joins only the workspace that verified it');

update auth.users set email = 'owner@gmail.com' where id = tests.get_supabase_uid('join_owner');
select is((select count(*) from public.workspace_email_auto_join where workspace_id = (select workspace_id from email_join_state where name = 'main')), 1::bigint, 'Auto-join stays on when the owner changes email, because DNS proves the domain');
select tests.authenticate_as('join_owner');
select lives_ok(
  $$ select public.set_workspace_email_auto_join((select workspace_id from email_join_state where name = 'main'), true) $$,
  'An owner with a personal email can turn on auto-join for verified domains'
);
reset role;

do $$
declare v_domain text;
begin
  foreach v_domain in array array['gmail.com', 'googlemail.com', 'outlook.com', 'hotmail.co.uk', 'yahoo.co.jp', 'icloud.com', 'privaterelay.appleid.com', 'proton.me', 'pm.me', 'fastmail.com', 'person.fastmail.com', 'hey.com', 'mail.com', 'qq.com', 'naver.com', 'duck.com', 'mozmail.com', 'mailinator.com'] loop
    update auth.users set email = 'owner@' || v_domain where id = tests.get_supabase_uid('join_owner');
    if private.email_auto_join_domain(tests.get_supabase_uid('join_owner')) is not null then
      raise exception 'Public domain was accepted: %', v_domain;
    end if;
  end loop;
end;
$$;
select pass('Common public, regional, relay, alias, and disposable domains are excluded');

update auth.users set email = 'owner@auto-join-company.test' where id = tests.get_supabase_uid('join_owner');
select tests.authenticate_as('join_owner');
select public.set_workspace_email_auto_join((select workspace_id from email_join_state where name = 'main'), true);
reset role;
select tests.create_supabase_user('join_new', 'new@auto-join-company.test');
update auth.users set email_confirmed_at = now() where id = tests.get_supabase_uid('join_new');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_new')), 1::bigint, 'A new signup joins after its email is verified');

delete from public.workspace_verified_domains where workspace_id = (select workspace_id from email_join_state where name = 'main');
select tests.authenticate_as('join_owner');
select results_eq(
  $$ select enabled, verified from public.get_workspace_email_auto_join((select workspace_id from email_join_state where name = 'main')) $$,
  $$ values (true, false) $$,
  'The owner sees an auto-join setting whose domain is no longer verified'
);
reset role;
select tests.create_supabase_user('join_unproven', 'unproven@auto-join-company.test');
update auth.users set email_confirmed_at = now(), last_sign_in_at = now() where id = tests.get_supabase_uid('join_unproven');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_unproven')), 0::bigint, 'An auto-join setting on a domain the workspace has not verified adds nobody');
insert into public.workspace_verified_domains (workspace_id, domain, status, verified_at)
select workspace_id, 'auto-join-company.test', 'verified', now() from email_join_state where name = 'main';
update auth.users set last_sign_in_at = now() where id = tests.get_supabase_uid('join_unproven');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_unproven')), 1::bigint, 'Verifying the domain resumes automatic joining for the existing setting');

-- Auto-join covers every domain the workspace verified; managers list and remove claims.
select tests.create_supabase_user('join_second', 'person@second-join-company.test');
select tests.create_supabase_user('join_second_later', 'later@second-join-company.test');
select tests.create_supabase_user('join_second_unconfirmed', 'unconfirmed@second-join-company.test');
update auth.users set email_confirmed_at = now() where id = tests.get_supabase_uid('join_second');
select tests.authenticate_as('join_owner');
select results_eq(
  $$ select domain, status from public.claim_workspace_domain((select workspace_id from email_join_state where name = 'main'), 'second-join-company.test') $$,
  $$ values ('second-join-company.test'::text, 'unverified'::text) $$,
  'The owner adds a second domain'
);
select results_eq(
  $$ select domain, status from public.list_workspace_domains((select workspace_id from email_join_state where name = 'main')) $$,
  $$ values ('auto-join-company.test'::text, 'verified'::text), ('second-join-company.test'::text, 'unverified'::text) $$,
  'The owner lists every domain claim with its status'
);
reset role;
update auth.users set last_sign_in_at = now() where id = tests.get_supabase_uid('join_second');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_second')), 0::bigint, 'An unverified second domain adds nobody');
update public.workspace_verified_domains set status = 'pending_review' where workspace_id = (select workspace_id from email_join_state where name = 'main') and domain = 'second-join-company.test';
update auth.users set last_sign_in_at = now() where id = tests.get_supabase_uid('join_second');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_second')), 0::bigint, 'A second domain awaiting review adds nobody');
select tests.authenticate_as_service_role();
select results_eq(
  $$
    select status from public.mark_workspace_domain_verified(
      (select workspace_id from email_join_state where name = 'main'),
      'second-join-company.test',
      (select verification_token from public.workspace_verified_domains where workspace_id = (select workspace_id from email_join_state where name = 'main') and domain = 'second-join-company.test')
    )
  $$,
  $$ values ('verified'::text) $$,
  'The second domain is verified once its TXT record is found'
);
select tests.clear_authentication();
reset role;
update auth.users set last_sign_in_at = now() where id = tests.get_supabase_uid('join_second');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_second')), 1::bigint, 'People on every verified domain join on sign-in');
update auth.users set email_confirmed_at = null, last_sign_in_at = now() where id = tests.get_supabase_uid('join_second_unconfirmed');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_second_unconfirmed')), 0::bigint, 'An unconfirmed account on a second domain cannot join');

update public.workspace_memberships set role = 'admin' where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_invited');
select tests.authenticate_as('join_invited');
select results_eq(
  $$ select domain from public.list_workspace_domains((select workspace_id from email_join_state where name = 'main')) $$,
  $$ values ('auto-join-company.test'::text), ('second-join-company.test'::text) $$,
  'An admin can list the domains'
);
reset role;
select tests.authenticate_as('join_full');
select throws_ok(
  $$ select * from public.list_workspace_domains((select workspace_id from email_join_state where name = 'main')) $$,
  '42501', 'workspace policy operation not permitted', 'A member cannot list the domains'
);
select throws_ok(
  $$ select public.remove_workspace_domain((select workspace_id from email_join_state where name = 'main'), 'second-join-company.test') $$,
  '42501', 'workspace policy operation not permitted', 'A member cannot remove a domain'
);
reset role;
select tests.authenticate_as('join_outside');
select throws_ok(
  $$ select * from public.list_workspace_domains((select workspace_id from email_join_state where name = 'main')) $$,
  '42501', 'workspace policy operation not permitted', 'Someone outside the workspace cannot list its domains'
);
reset role;
select ok(not has_function_privilege('anon', 'public.list_workspace_domains(uuid)', 'EXECUTE'), 'Anonymous callers cannot list domains');
select ok(not has_function_privilege('anon', 'public.remove_workspace_domain(uuid,text)', 'EXECUTE'), 'Anonymous callers cannot remove domains');

insert into public.workspace_policies (workspace_id, require_sso)
select workspace_id, true from email_join_state where name = 'main'
on conflict (workspace_id) do update set require_sso = true;
select tests.authenticate_as('join_invited');
select throws_ok(
  $$ select public.remove_workspace_domain((select workspace_id from email_join_state where name = 'main'), 'second-join-company.test') $$,
  '22023', 'turn off Require SSO before removing a verified email domain',
  'A verified domain cannot be removed while Require SSO is on'
);
select * from public.claim_workspace_domain((select workspace_id from email_join_state where name = 'main'), 'third-join-company.test');
reset role;
create extension if not exists dblink with schema extensions;
select extensions.dblink_connect('domain_verification', format(
  'hostaddr=%s user=postgres password=postgres dbname=%s', inet_server_addr(), current_database()));
select extensions.dblink_exec('domain_verification', 'BEGIN');
select * from extensions.dblink('domain_verification',
  $$select pg_advisory_xact_lock(hashtextextended('workspace_verified_domains:third-join-company.test', 0))::text$$
) as verifying(lock text);
select tests.authenticate_as('join_invited');
set local lock_timeout = '200ms';
select throws_ok(
  $$ select public.remove_workspace_domain((select workspace_id from email_join_state where name = 'main'), 'third-join-company.test') $$,
  '55P03', null,
  'Removing a domain waits for its verification to finish'
);
set local lock_timeout = 0;
reset role;
select extensions.dblink_exec('domain_verification', 'ROLLBACK');
select extensions.dblink_disconnect('domain_verification');
select tests.authenticate_as('join_invited');
select lives_ok(
  $$ select public.remove_workspace_domain((select workspace_id from email_join_state where name = 'main'), 'third-join-company.test') $$,
  'An unverified domain can be removed while Require SSO is on'
);
reset role;
update public.workspace_policies set require_sso = false where workspace_id = (select workspace_id from email_join_state where name = 'main');
select tests.authenticate_as('join_invited');
select lives_ok(
  $$ select public.remove_workspace_domain((select workspace_id from email_join_state where name = 'main'), ' Second-Join-Company.test ') $$,
  'An admin can remove a verified domain'
);
select results_eq(
  $$ select domain from public.list_workspace_domains((select workspace_id from email_join_state where name = 'main')) $$,
  $$ values ('auto-join-company.test'::text) $$,
  'Removed domains leave the list'
);
reset role;
update auth.users set email_confirmed_at = now(), last_sign_in_at = now() where id = tests.get_supabase_uid('join_second_later');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_second_later')), 0::bigint, 'A removed domain stops adding people');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_second') and deleted_at is null), 1::bigint, 'Removing a domain keeps the people who joined through it');

delete from stripe.active_entitlements
where customer = (select stripe_customer_id from public.workspaces where id = (select workspace_id from email_join_state where name = 'main'));
select tests.create_supabase_user('join_unpaid', 'unpaid@auto-join-company.test');
update auth.users set email_confirmed_at = now(), last_sign_in_at = now() where id = tests.get_supabase_uid('join_unpaid');
select is((select count(*) from public.workspace_memberships where workspace_id = (select workspace_id from email_join_state where name = 'main') and user_id = tests.get_supabase_uid('join_unpaid')), 0::bigint, 'A downgraded workspace stops automatically adding members');
select tests.enable_workspace_plan((select workspace_id from email_join_state where name = 'main'), 'team', 20);

update public.workspaces set owner_user_id = tests.get_supabase_uid('join_full') where id = (select workspace_id from email_join_state where name = 'main');
select is((select count(*) from public.workspace_email_auto_join where workspace_id = (select workspace_id from email_join_state where name = 'main')), 0::bigint, 'Ownership transfer requires the new owner to opt in again');

select * from finish();
rollback;
