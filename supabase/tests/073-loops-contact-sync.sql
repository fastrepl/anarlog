begin;
select plan(3);

select tests.create_supabase_user('loops_without_vault', 'loops-without-vault@example.com');
select is(
  (select count(*) from net.http_request_queue),
  0::bigint,
  'Loops contact sync sends nothing while its Vault secrets are missing'
);

select vault.create_secret('https://loops.test/supabase', 'loops_supabase_webhook_url');
select vault.create_secret('loops-test-secret', 'loops_supabase_webhook_secret');
select tests.create_supabase_user(
  'loops_with_vault',
  'loops-with-vault@example.com',
  '+15555550100',
  '{"first_name": "Ada", "last_name": "Lovelace", "full_name": "Ada Lovelace"}'
);
update auth.users
set email = 'loops-renamed@example.com',
  encrypted_password = 'password-hash',
  recovery_token = 'recovery-token',
  raw_app_meta_data = '{"provider": "email"}'
where id = tests.get_supabase_uid('loops_with_vault');

select results_eq(
  $$
    select method::text, url, headers ->> 'Loops-Secret', convert_from(body, 'UTF8')::jsonb ->> 'type'
    from net.http_request_queue
    order by id
  $$,
  $$
    values
      ('POST', 'https://loops.test/supabase', 'loops-test-secret', 'INSERT'),
      ('POST', 'https://loops.test/supabase', 'loops-test-secret', 'UPDATE')
  $$,
  'Loops contact sync posts auth user changes to the Vault endpoint with the Vault secret header'
);

select results_eq(
  $$
    select convert_from(body, 'UTF8')::jsonb -> 'record', convert_from(body, 'UTF8')::jsonb -> 'old_record'
    from net.http_request_queue
    order by id
  $$,
  $$
    values
      (
        jsonb_build_object(
          'id', tests.get_supabase_uid('loops_with_vault'),
          'email', 'loops-with-vault@example.com',
          'raw_user_meta_data', '{"first_name": "Ada", "last_name": "Lovelace"}'::jsonb
        ),
        'null'::jsonb
      ),
      (
        jsonb_build_object(
          'id', tests.get_supabase_uid('loops_with_vault'),
          'email', 'loops-renamed@example.com',
          'raw_user_meta_data', '{"first_name": "Ada", "last_name": "Lovelace"}'::jsonb
        ),
        jsonb_build_object(
          'id', tests.get_supabase_uid('loops_with_vault'),
          'email', 'loops-with-vault@example.com',
          'raw_user_meta_data', '{"first_name": "Ada", "last_name": "Lovelace"}'::jsonb
        )
      )
  $$,
  'Loops contact sync sends only the user ID, email, and name metadata, never credentials, tokens, phone, or app metadata'
);

select * from finish();
rollback;
