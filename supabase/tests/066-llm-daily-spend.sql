begin;
select plan(6);

select tests.create_supabase_user('llm_spender', 'llm-spender@example.com');
select tests.create_supabase_user('llm_other', 'llm-other@example.com');

select ok(
  has_function_privilege('service_role', 'public.get_llm_spend_today(uuid)', 'EXECUTE')
    and has_function_privilege('service_role', 'public.record_llm_spend(uuid, numeric)', 'EXECUTE')
    and not has_function_privilege('authenticated', 'public.get_llm_spend_today(uuid)', 'EXECUTE')
    and not has_function_privilege('authenticated', 'public.record_llm_spend(uuid, numeric)', 'EXECUTE')
    and not has_function_privilege('anon', 'public.record_llm_spend(uuid, numeric)', 'EXECUTE'),
  'Only the service role reads or records LLM spend'
);

insert into private.llm_daily_spend (user_id, day, cost_usd, requests)
values
  (tests.get_supabase_uid('llm_spender'), (now() at time zone 'utc')::date - 1, 40, 10),
  (tests.get_supabase_uid('llm_spender'), (now() at time zone 'utc')::date - 45, 5, 1);

select public.record_llm_spend(tests.get_supabase_uid('llm_spender'), 1.25);
select public.record_llm_spend(tests.get_supabase_uid('llm_spender'), 0.5);
select public.record_llm_spend(tests.get_supabase_uid('llm_other'), 3);

select is(
  public.get_llm_spend_today(tests.get_supabase_uid('llm_spender')),
  1.75::numeric,
  'Spend accumulates per account for the current UTC day only'
);

select is(
  (select requests from private.llm_daily_spend
   where user_id = tests.get_supabase_uid('llm_spender')
     and day = (now() at time zone 'utc')::date),
  2,
  'Each recorded completion counts as one request'
);

select is(
  (select count(*)::integer from private.llm_daily_spend
   where user_id = tests.get_supabase_uid('llm_spender')),
  2,
  'Rows older than 30 days are pruned on write'
);

select is(
  public.get_llm_spend_today(gen_random_uuid()),
  0::numeric,
  'An account without spend today reads zero'
);

select throws_ok(
  format('select public.record_llm_spend(%L, -1)', tests.get_supabase_uid('llm_spender')),
  '22023',
  'Invalid LLM spend',
  'Negative spend is rejected'
);

select * from finish();
rollback;
