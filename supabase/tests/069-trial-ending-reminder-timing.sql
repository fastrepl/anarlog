begin;
select plan(9);

insert into stripe.customers (id, email, name, invoice_settings, default_source)
values
  ('cus_timing_seven', 'seven@example.com', null, '{}'::jsonb, null),
  ('cus_timing_five', 'five@example.com', null, '{}'::jsonb, null),
  ('cus_timing_short', 'short@example.com', null, '{}'::jsonb, null),
  ('cus_timing_thirty', 'thirty@example.com', null, '{}'::jsonb, null);

insert into stripe.subscriptions (
  id,
  customer,
  status,
  trial_start,
  trial_end,
  default_payment_method
)
select
  'sub_timing_' || length_name,
  'cus_timing_' || length_name,
  'trialing',
  to_jsonb(extract(epoch from '2026-12-01 00:00:00+00'::timestamptz)::bigint),
  to_jsonb(
    extract(epoch from '2026-12-01 00:00:00+00'::timestamptz + trial_length)::bigint
  ),
  null
from (
  values
    ('seven', interval '7 days'),
    ('five', interval '5 days'),
    ('short', interval '5 days' - interval '1 second'),
    ('thirty', interval '30 days')
) as trial (length_name, trial_length);

select is_empty(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-01 00:00:00+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  'A 7-day trial gets no reminder when it starts'
);

select is_empty(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-01 23:59:59+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  'No short-trial reminder within 24 hours of the start'
);

select results_eq(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-02 00:00:00+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  array['sub_timing_five'::text, 'sub_timing_seven'::text],
  'Short trials are due 24 hours after the start'
);

select results_eq(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-02 22:59:59+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  array['sub_timing_five'::text, 'sub_timing_seven'::text],
  'Short-trial reminders stay due for the whole window'
);

select is_empty(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-02 23:00:00+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  'Short-trial reminders leave the window after 23 hours'
);

select is_empty(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-04 00:00:00+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  'A 7-day trial gets no reminder alongside the Stripe 3-day email'
);

select is_empty(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-23 23:59:59+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  'A 30-day trial is not due one second early'
);

select results_eq(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-24 00:00:00+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  array['sub_timing_thirty'::text],
  'A 30-day trial is still due 7 days before the end'
);

select is_empty(
  $$
  select subscription_id
  from public.list_due_trial_reminders(
    '2026-12-24 23:00:00+00'::timestamptz,
    82800
  )
  where subscription_id like 'sub_timing_%'
  $$,
  'A 30-day trial leaves the window after 23 hours'
);

select * from finish();
rollback;
