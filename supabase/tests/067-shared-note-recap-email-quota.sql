begin;
select plan(11);

select tests.create_supabase_user('recap_owner', 'recap-owner@example.com');
select tests.create_supabase_user('recap_other', 'recap-other@example.com');

select tests.authenticate_as_service_role();

select lives_ok(
  $$select public.reserve_shared_note_recap_email(
    tests.get_supabase_uid('recap_owner'), repeat('a', 64), 20
  )$$,
  'A first recap delivery is reserved'
);

select public.reserve_shared_note_recap_email(
  tests.get_supabase_uid('recap_owner'), repeat('a', 64), 20
);

select is(
  (select count(*)::integer from public.shared_note_recap_email_deliveries
    where user_id = tests.get_supabase_uid('recap_owner')),
  1,
  'Retrying the same delivery on the same day is not counted again'
);

select public.reserve_shared_note_recap_email(
  tests.get_supabase_uid('recap_owner'), lpad(to_hex(n), 64, '0'), 20
)
from generate_series(1, 9) as n;

select throws_ok(
  $$select public.reserve_shared_note_recap_email(
    tests.get_supabase_uid('recap_owner'), repeat('b', 64), 1
  )$$,
  '54000',
  'recap email quota exhausted',
  'An account cannot email more than 200 recipients a day'
);

select lives_ok(
  $$select public.reserve_shared_note_recap_email(
    tests.get_supabase_uid('recap_owner'), repeat('a', 64), 20
  )$$,
  'A retry of an already reserved delivery still goes through at the limit'
);

select lives_ok(
  $$select public.reserve_shared_note_recap_email(
    tests.get_supabase_uid('recap_other'), repeat('a', 64), 20
  )$$,
  'Another account has its own quota'
);

update public.shared_note_recap_email_deliveries
set sent_on = sent_on - 1
where user_id = tests.get_supabase_uid('recap_owner');

select public.reserve_shared_note_recap_email(
  tests.get_supabase_uid('recap_owner'), lpad(to_hex(n), 64, '0'), 1
)
from generate_series(100, 149) as n;

select is(
  (select count(*)::integer from public.shared_note_recap_email_deliveries
    where user_id = tests.get_supabase_uid('recap_owner')),
  50,
  'Earlier days no longer count and are pruned'
);

select throws_ok(
  $$select public.reserve_shared_note_recap_email(
    tests.get_supabase_uid('recap_owner'), repeat('b', 64), 1
  )$$,
  '54000',
  'recap email quota exhausted',
  'An account cannot send more than 50 recap emails a day'
);

select throws_ok(
  $$select public.reserve_shared_note_recap_email(
    tests.get_supabase_uid('recap_other'), 'client-chosen-id', 1
  )$$,
  '22023',
  'invalid recap email delivery',
  'Delivery keys must be server-derived digests'
);

select tests.authenticate_as('recap_owner');

select throws_ok(
  $$select public.reserve_shared_note_recap_email(
    tests.get_supabase_uid('recap_owner'), repeat('c', 64), 1
  )$$,
  '42501',
  null,
  'Signed-in users cannot call the function directly'
);

select throws_ok(
  $$select count(*) from public.shared_note_recap_email_deliveries$$,
  '42501',
  null,
  'Signed-in users cannot read recap deliveries'
);

select tests.clear_authentication();

select throws_ok(
  $$select public.reserve_shared_note_recap_email(
    tests.get_supabase_uid('recap_owner'), repeat('c', 64), 1
  )$$,
  '42501',
  null,
  'Anonymous callers cannot call the function'
);

select * from finish();
rollback;
