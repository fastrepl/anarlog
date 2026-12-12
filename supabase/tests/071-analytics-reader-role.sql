begin;
select plan(6);

select is(
  (
    select array_agg(n.nspname || '.' || c.relname order by n.nspname, c.relname)
    from pg_class c
    join pg_namespace n on n.oid = c.relnamespace
    where n.nspname not in ('stripe', 'pg_catalog', 'information_schema')
      and c.relkind in ('r', 'p', 'v', 'm', 'f')
      and c.relpersistence <> 't'
      and has_schema_privilege('analytics_reader', n.oid, 'USAGE')
      and has_table_privilege('analytics_reader', c.oid, 'SELECT')
      and not (has_schema_privilege('public', n.oid, 'USAGE') and has_table_privilege('public', c.oid, 'SELECT'))
  ),
  array['analytics.users', 'public.profiles'],
  'Outside the Stripe mirror, analytics_reader reads only analytics.users and profiles beyond what every role can'
);

select ok(
  has_table_privilege('analytics_reader', 'stripe.customers', 'SELECT')
    and has_column_privilege('analytics_reader', 'stripe.payment_intents', 'id', 'SELECT')
    and has_column_privilege('analytics_reader', 'stripe.checkout_sessions', 'id', 'SELECT'),
  'analytics_reader reads the Stripe mirror'
);

select ok(
  not has_column_privilege('analytics_reader', 'stripe.checkout_sessions', 'client_secret', 'SELECT')
    and not has_column_privilege('analytics_reader', 'stripe.payment_intents', 'client_secret', 'SELECT'),
  'analytics_reader cannot read Stripe client secrets'
);

select is(
  (select setconfig from pg_db_role_setting where setrole = 'analytics_reader'::regrole and setdatabase = 0),
  array['default_transaction_read_only=on'],
  'analytics_reader sessions are read-only by default'
);

select ok(
  not (select rolcanlogin from pg_roles where rolname = 'analytics_reader'),
  'analytics_reader has no direct login'
);

insert into auth.users (id, email, created_at, updated_at)
values ('00000000-0000-0000-0000-0000000000b1', 'reader@example.com', now(), now());
insert into public.profiles (id)
values ('00000000-0000-0000-0000-0000000000b1')
on conflict (id) do nothing;

grant analytics_reader to postgres with set true;
set local role analytics_reader;
select set_config(
  'test.reader_profiles',
  (select count(*)::text from public.profiles where id = '00000000-0000-0000-0000-0000000000b1'),
  true
);
reset role;

select is(
  current_setting('test.reader_profiles'),
  '1',
  'Row level security lets analytics_reader read profiles'
);

select * from finish();
rollback;
