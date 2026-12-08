begin;
select plan(10);

select tests.create_supabase_user('unlink_trial_owner', 'unlink-owner@example.com');
select tests.create_supabase_user('unlink_other_device', 'unlink-other-device@example.com');

select tests.authenticate_as('unlink_trial_owner');
select isnt(
  (select reservation_id from public.reserve_pro_trial('native', 'a1b2c3d4e5f60718')),
  null,
  'The first account claims its email and device for a trial'
);
reset role;

insert into private.account_deletion_jobs (owner_user_id, stripe_deleted_at, prefix_swept_at, e2ee_purged_at)
values (tests.get_supabase_uid('unlink_trial_owner'), now(), now(), now());
delete from auth.users where id = (select tests.get_supabase_uid('unlink_trial_owner'));

select results_eq(
  $$ select kind, user_id is null, created_at is null, unlinked_at is not null from private.pro_trial_identity_claims where identity_hash in (extensions.digest('unlink-owner@example.com', 'sha256'), extensions.digest('a1b2c3d4e5f60718', 'sha256')) order by kind $$,
  $$ values ('device'::text, true, true, true), ('email'::text, true, true, true) $$,
  'Deleting the account keeps only its unlinked email and device hashes'
);

select tests.create_supabase_user('unlink_returning', 'unlink-owner@example.com');
select tests.authenticate_as('unlink_returning');
select is(public.can_start_trial(), false, 'A new account on a deleted account''s email cannot start another trial');
select is(
  (select count(*) from public.reserve_pro_trial('web')),
  0::bigint,
  'A new account on a deleted account''s email cannot reserve another trial'
);
reset role;

select tests.authenticate_as('unlink_other_device');
select is(
  public.can_start_trial('a1b2c3d4e5f60718'),
  false,
  'A new account on a deleted account''s device cannot start another trial'
);
select is(
  (select count(*) from public.reserve_pro_trial('native', 'a1b2c3d4e5f60718')),
  0::bigint,
  'A new account on a deleted account''s device cannot reserve another trial'
);
reset role;
select ok(
  not has_function_privilege('anon', 'public.purge_unlinked_trial_identity_claims()', 'execute')
    and not has_function_privilege('authenticated', 'public.purge_unlinked_trial_identity_claims()', 'execute')
    and has_function_privilege('service_role', 'public.purge_unlinked_trial_identity_claims()', 'execute'),
  'Only the service role can purge trial hashes'
);

update private.pro_trial_identity_claims
set unlinked_at = case kind
  when 'email' then now() - interval '12 months' + interval '1 second'
  else now() - interval '12 months'
end
where identity_hash in (extensions.digest('unlink-owner@example.com', 'sha256'), extensions.digest('a1b2c3d4e5f60718', 'sha256'));

select tests.authenticate_as_service_role();
select is(public.purge_unlinked_trial_identity_claims(), 1, 'The purge deletes hashes unlinked 12 months ago');
select tests.clear_authentication();
reset role;

select results_eq(
  $$ select kind from private.pro_trial_identity_claims where identity_hash in (extensions.digest('unlink-owner@example.com', 'sha256'), extensions.digest('a1b2c3d4e5f60718', 'sha256')) $$,
  $$ values ('email'::text) $$,
  'Hashes unlinked less than 12 months ago are kept'
);

select tests.authenticate_as('unlink_other_device');
select is(
  public.can_start_trial('a1b2c3d4e5f60718'),
  true,
  'A purged device hash no longer blocks a trial'
);
reset role;

select * from finish();
rollback;
