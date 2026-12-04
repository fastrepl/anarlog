begin;
select plan(8);

select lives_ok(
  $$select public.issue_desktop_auth_code(
    extensions.digest('code-a', 'sha256'),
    repeat('a', 43),
    decode(repeat('00', 40), 'hex')
  )$$,
  'The service issues a desktop auth code'
);

select results_eq(
  $$select code_challenge, octet_length(sealed_session)
    from public.redeem_desktop_auth_code(extensions.digest('code-a', 'sha256'))$$,
  $$values (repeat('a', 43), 40)$$,
  'Redeeming returns the challenge and sealed session'
);

select is_empty(
  $$select * from public.redeem_desktop_auth_code(extensions.digest('code-a', 'sha256'))$$,
  'A code can be redeemed only once'
);

insert into private.desktop_auth_codes (
  code_hash, code_challenge, sealed_session, created_at, expires_at
) values (
  extensions.digest('code-expired', 'sha256'),
  repeat('b', 43),
  decode(repeat('00', 40), 'hex'),
  now() - interval '10 minutes',
  now() - interval '5 minutes'
);

select is_empty(
  $$select * from public.redeem_desktop_auth_code(extensions.digest('code-expired', 'sha256'))$$,
  'An expired code is not redeemed'
);

select is(
  (select count(*)::int from private.desktop_auth_codes
    where code_hash = extensions.digest('code-expired', 'sha256')),
  0,
  'Redeeming an expired code removes it'
);

select throws_ok(
  $$select public.issue_desktop_auth_code(
    extensions.digest('code-b', 'sha256'),
    'not a challenge',
    decode(repeat('00', 40), 'hex')
  )$$,
  '23514',
  null,
  'A malformed challenge is rejected'
);

select ok(
  not has_function_privilege('anon', 'public.redeem_desktop_auth_code(bytea)', 'EXECUTE')
  and not has_function_privilege('authenticated', 'public.redeem_desktop_auth_code(bytea)', 'EXECUTE')
  and not has_function_privilege('anon', 'public.issue_desktop_auth_code(bytea, text, bytea)', 'EXECUTE')
  and not has_function_privilege('authenticated', 'public.issue_desktop_auth_code(bytea, text, bytea)', 'EXECUTE'),
  'Only the service can issue or redeem desktop auth codes'
);

select ok(
  not has_table_privilege('service_role', 'private.desktop_auth_codes', 'SELECT')
  and not has_table_privilege('authenticated', 'private.desktop_auth_codes', 'SELECT')
  and not has_table_privilege('anon', 'private.desktop_auth_codes', 'SELECT'),
  'No API role can read desktop auth codes directly'
);

select * from finish();
rollback;
