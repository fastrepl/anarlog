begin;
select plan(10);

select tests.create_supabase_user('email_owner', 'email-owner@example.com');
select tests.create_supabase_user('email_other', 'email-other@example.com');

select tests.authenticate_as_service_role();

select lives_ok(
  $$select public.reserve_account_email(
    tests.get_supabase_uid('email_owner'), repeat('a', 64), 20
  )$$,
  'A first email delivery is reserved'
);

select public.reserve_account_email(
  tests.get_supabase_uid('email_owner'), repeat('a', 64), 20
);

select is(
  (select count(*)::integer from public.account_email_deliveries
    where user_id = tests.get_supabase_uid('email_owner')),
  1,
  'Retrying the same delivery on the same day is not counted again'
);

select public.reserve_account_email(
  tests.get_supabase_uid('email_owner'), lpad(to_hex(n), 64, '0'), 20
)
from generate_series(1, 14) as n;

select throws_ok(
  $$select public.reserve_account_email(
    tests.get_supabase_uid('email_owner'), repeat('b', 64), 1
  )$$,
  '54000',
  'daily email quota exhausted',
  'An account cannot email more than 300 recipients a day'
);

select lives_ok(
  $$select public.reserve_account_email(
    tests.get_supabase_uid('email_owner'), repeat('a', 64), 20
  )$$,
  'A retry of an already reserved delivery still goes through at the limit'
);

select lives_ok(
  $$select public.reserve_account_email(
    tests.get_supabase_uid('email_other'), repeat('a', 64), 20
  )$$,
  'Another account has its own quota'
);

update public.account_email_deliveries
set sent_on = sent_on - 1
where user_id = tests.get_supabase_uid('email_owner');

select public.reserve_account_email(
  tests.get_supabase_uid('email_owner'), repeat('b', 64), 1
);

select is(
  (select count(*)::integer from public.account_email_deliveries
    where user_id = tests.get_supabase_uid('email_owner')),
  1,
  'Earlier days no longer count and are pruned'
);

select throws_ok(
  $$select public.reserve_account_email(
    tests.get_supabase_uid('email_other'), 'client-chosen-id', 1
  )$$,
  '22023',
  'invalid email delivery',
  'Delivery keys must be server-derived digests'
);

select tests.authenticate_as('email_owner');

select throws_ok(
  $$select public.reserve_account_email(
    tests.get_supabase_uid('email_owner'), repeat('c', 64), 1
  )$$,
  '42501',
  null,
  'Signed-in users cannot call the function directly'
);

select throws_ok(
  $$select count(*) from public.account_email_deliveries$$,
  '42501',
  null,
  'Signed-in users cannot read email deliveries'
);

select tests.clear_authentication();

select throws_ok(
  $$select public.reserve_account_email(
    tests.get_supabase_uid('email_owner'), repeat('c', 64), 1
  )$$,
  '42501',
  null,
  'Anonymous callers cannot call the function'
);

select * from finish();
rollback;
