begin;
select plan(4);

select is(
  (
    select array_agg(column_name::text order by column_name)
    from information_schema.columns
    where table_schema = 'analytics' and table_name = 'users'
  ),
  array[
    'confirmed_at', 'created_at', 'deleted_at', 'id', 'is_anonymous', 'is_internal',
    'is_sso_user', 'last_sign_in_at', 'provider', 'updated_at'
  ],
  'analytics.users exposes no email, phone, metadata or credential columns'
);

select ok(
  not has_schema_privilege('anon', 'analytics', 'USAGE')
    and not has_schema_privilege('authenticated', 'analytics', 'USAGE')
    and not has_table_privilege('anon', 'analytics.users', 'SELECT')
    and not has_table_privilege('authenticated', 'analytics.users', 'SELECT'),
  'API roles cannot read analytics.users'
);

insert into auth.users (id, email, created_at, updated_at, raw_app_meta_data)
values
  ('00000000-0000-0000-0000-0000000000a1', 'Someone@FastRepl.com', now(), now(), '{"provider":"google"}'),
  ('00000000-0000-0000-0000-0000000000a2', 'anarlog.so@passmail.net', now(), now(), '{"provider":"email"}');

select is(
  (select is_internal from analytics.users where id = '00000000-0000-0000-0000-0000000000a1'),
  true,
  'Team domains are internal, case-insensitively'
);

select is(
  (select is_internal from analytics.users where id = '00000000-0000-0000-0000-0000000000a2'),
  false,
  'A team domain elsewhere in the address is not internal'
);

select * from finish();
rollback;
