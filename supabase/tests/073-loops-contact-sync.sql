begin;
select plan(2);

select tests.create_supabase_user('loops_without_vault', 'loops-without-vault@example.com');
select is(
  (select count(*) from net.http_request_queue),
  0::bigint,
  'Loops contact sync sends nothing while its Vault secrets are missing'
);

select vault.create_secret('https://loops.test/supabase', 'loops_supabase_webhook_url');
select vault.create_secret('loops-test-secret', 'loops_supabase_webhook_secret');
select tests.create_supabase_user('loops_with_vault', 'loops-with-vault@example.com');

select results_eq(
  $$
    select
      method::text,
      url,
      headers ->> 'Loops-Secret',
      convert_from(body, 'UTF8')::jsonb ->> 'type',
      convert_from(body, 'UTF8')::jsonb #>> '{record,email}'
    from net.http_request_queue
  $$,
  $$ values ('POST', 'https://loops.test/supabase', 'loops-test-secret', 'INSERT', 'loops-with-vault@example.com') $$,
  'Loops contact sync posts auth user changes to the Vault endpoint with the Vault secret header'
);

select * from finish();
rollback;
